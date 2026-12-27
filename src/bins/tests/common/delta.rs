//! Builds installed folders and delta packages for tests.

use std::{collections::BTreeMap, fs, io::Write, path::Path};

use velopack::file_manifest::Sha256Hash;
use zip::{write::SimpleFileOptions, CompressionMethod, ZipWriter};

pub type Files = BTreeMap<String, Vec<u8>>;

/// Where the version manifest sits in an app folder: inside a macOS .app's `Contents/Resources`, at the top elsewhere.
#[cfg(target_os = "macos")]
pub const VERSION: &str = "Contents/Resources/pkg.version";
#[cfg(not(target_os = "macos"))]
pub const VERSION: &str = "pkg.version";

pub struct XorShift(u64);

impl XorShift {
    fn next(&mut self) -> u64 {
        self.0 ^= self.0 << 13;
        self.0 ^= self.0 >> 7;
        self.0 ^= self.0 << 17;
        self.0
    }
}

pub fn random_bytes(len: usize, seed: u64) -> Vec<u8> {
    let mut rng = XorShift(seed);
    let mut out = Vec::with_capacity(len + 8);
    while out.len() < len {
        out.extend_from_slice(&rng.next().to_le_bytes());
    }
    out.truncate(len);
    out
}

pub fn text_bytes(len: usize, seed: u64) -> Vec<u8> {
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
pub fn edited(data: &[u8], seed: u64) -> Vec<u8> {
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

pub fn nuspec(version: &str) -> Vec<u8> {
    format!(
        "<?xml version=\"1.0\" encoding=\"utf-8\"?><package><metadata><id>App</id><version>{version}</version><mainExe>App.exe</mainExe></metadata></package>"
    )
    .into_bytes()
}

pub fn sha(bytes: &[u8]) -> String {
    Sha256Hash::of(bytes).to_string()
}

pub fn manifest_bytes(files: &Files) -> Vec<u8> {
    let mut text = String::from("pkgmanifest 1\n");
    for (path, data) in files {
        text.push_str(&format!("{}\t{}\t{}\n", sha(data), data.len(), path));
    }
    text.into_bytes()
}

pub fn delta_header(base_manifest: &[u8]) -> Vec<u8> {
    format!("pkgdelta 1\nbase\t{}\n", sha(base_manifest)).into_bytes()
}

pub fn highbit(v: u64) -> u32 {
    64 - v.leading_zeros()
}

/// A zstd patch of `old` into `new`, the way `zstd --patch-from` makes one: `old` as a referenced prefix.
pub fn make_patch(old: &[u8], new: &[u8]) -> Vec<u8> {
    let mut encoder = zstd::stream::write::Encoder::with_ref_prefix(Vec::new(), 19, old).unwrap();
    encoder.long_distance_matching(true).unwrap();
    encoder.include_checksum(true).unwrap();
    encoder.set_pledged_src_size(Some(new.len() as u64)).unwrap();
    encoder.window_log(highbit((old.len() + new.len()) as u64).max(10) + 1).unwrap();
    encoder.write_all(new).unwrap();
    encoder.finish().unwrap()
}

#[derive(Clone, Copy)]
pub enum Carry {
    Whole(CompressionMethod),
    Patch,
}

pub type Entries = Vec<(String, Vec<u8>, CompressionMethod)>;

/// The entries of a delta from `base` to `new`, per the format: changed and new files whole as zstd unless `carry`
/// says otherwise, nothing for unchanged or removed files, the manifest last.
pub fn delta_entries(base_manifest: &[u8], base: &Files, new: &Files, carry: &[(&str, Carry)]) -> Entries {
    let mut entries: Entries = vec![
        ("App.nuspec".into(), b"<package/>".to_vec(), CompressionMethod::Deflated),
        ("lib/app/pkg.delta".into(), delta_header(base_manifest), CompressionMethod::Deflated),
    ];
    let overrides: BTreeMap<&str, Carry> = carry.iter().copied().collect();
    for (path, data) in new {
        let mode = match overrides.get(path.as_str()) {
            Some(mode) => *mode,
            None if base.get(path) == Some(data) => continue,
            None if path == VERSION || path == "Update.exe" => Carry::Whole(CompressionMethod::Deflated),
            None => Carry::Whole(CompressionMethod::Zstd),
        };
        match mode {
            Carry::Whole(method) => entries.push((format!("lib/app/{path}"), data.clone(), method)),
            Carry::Patch => entries.push((format!("patch/{path}"), make_patch(&base[path], data), CompressionMethod::Stored)),
        }
    }
    entries.push(("lib/app/pkg.manifest".into(), manifest_bytes(new), CompressionMethod::Deflated));
    entries
}

pub fn write_zip(path: &Path, entries: &Entries) {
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

pub fn write_delta(path: &Path, base_manifest: &[u8], base: &Files, new: &Files, carry: &[(&str, Carry)]) {
    write_zip(path, &delta_entries(base_manifest, base, new, carry));
}

pub fn write_installed(dir: &Path, files: &Files, with_manifest: bool) {
    for (path, data) in files {
        let full = dir.join(path);
        fs::create_dir_all(full.parent().unwrap()).unwrap();
        fs::write(full, data).unwrap();
    }
    if with_manifest {
        velopack::file_manifest::write_installed_manifest(dir, &manifest_bytes(files)).unwrap();
    }
}

pub fn read_tree(dir: &Path) -> Files {
    walkdir::WalkDir::new(dir)
        .min_depth(1)
        .into_iter()
        .map(|e| e.unwrap())
        .filter(|e| e.file_type().is_file())
        .map(|e| {
            let rel = e.path().strip_prefix(dir).unwrap().to_string_lossy().replace('\\', "/");
            (rel, fs::read(e.path()).unwrap())
        })
        .collect()
}

pub fn files(list: &[(&str, Vec<u8>)]) -> Files {
    list.iter().map(|(p, d)| (p.to_string(), d.clone())).collect()
}
