//! The file list a package carries in `lib/app/sq.manifest`, and the `lib/app/sq.delta` header of a delta package.

use std::fmt;

use sha2::{Digest, Sha256};

use crate::Error;

/// Name of the file manifest inside `lib/app/`, and inside an installed app folder.
pub const MANIFEST_FILE_NAME: &str = "pkg.manifest";
/// Name of the delta header inside a delta package's `lib/app/`.
pub const DELTA_FILE_NAME: &str = "pkg.delta";
/// Zip entry name of the file manifest.
pub const MANIFEST_ENTRY_NAME: &str = "lib/app/pkg.manifest";
/// Zip entry name of the delta header.
pub const DELTA_ENTRY_NAME: &str = "lib/app/pkg.delta";
/// Name of the version manifest (the package's nuspec) inside `lib/app/`, and inside an installed app folder.
pub const VERSION_FILE_NAME: &str = "pkg.version";
/// Zip entry name of the version manifest.
pub const VERSION_ENTRY_NAME: &str = "lib/app/pkg.version";
/// Name of the Windows updater inside `lib/app/`.
pub const UPDATER_FILE_NAME: &str = "Update.exe";
/// Zip entry name of the Windows updater.
pub const UPDATER_ENTRY_NAME: &str = "lib/app/Update.exe";
/// Prefix of the app files in a package.
pub const APP_ENTRY_PREFIX: &str = "lib/app/";
/// Prefix of the patches in a delta package.
pub const PATCH_ENTRY_PREFIX: &str = "patch/";
/// Suffix of an app entry that stands for a symbolic link. The entry holds the link's relative target, ending in `/`
/// when it points at a folder.
pub const SYMLINK_SUFFIX: &str = ".__symlink";
/// Extended attribute of an installed macOS .app holding its file manifest. Any file added to a signed bundle breaks its
/// seal, so the manifest is kept on the bundle folder itself.
#[cfg(target_os = "macos")]
pub const MANIFEST_XATTR_NAME: &str = "com.velopack.pkg-manifest";

/// Reads the file manifest an installed app folder keeps, or None if it has none. It is `pkg.manifest` in the folder,
/// and on macOS an extended attribute of the .app.
pub fn read_installed_manifest(app_dir: &std::path::Path) -> std::io::Result<Option<Vec<u8>>> {
    #[cfg(target_os = "macos")]
    {
        xattr::get(app_dir, MANIFEST_XATTR_NAME)
    }
    #[cfg(not(target_os = "macos"))]
    {
        match std::fs::read(app_dir.join(MANIFEST_FILE_NAME)) {
            Ok(bytes) => Ok(Some(bytes)),
            Err(e) if e.kind() == std::io::ErrorKind::NotFound => Ok(None),
            Err(e) => Err(e),
        }
    }
}

/// Stores the file manifest of an installed or staged app folder where [read_installed_manifest] finds it.
pub fn write_installed_manifest(app_dir: &std::path::Path, bytes: &[u8]) -> std::io::Result<()> {
    #[cfg(target_os = "macos")]
    {
        xattr::set(app_dir, MANIFEST_XATTR_NAME, bytes)
    }
    #[cfg(not(target_os = "macos"))]
    {
        std::fs::write(app_dir.join(MANIFEST_FILE_NAME), bytes)
    }
}

#[cfg(target_os = "macos")]
mod xattr {
    use std::{ffi::CString, io, os::unix::ffi::OsStrExt, path::Path};

    fn c_string(bytes: &[u8]) -> io::Result<CString> {
        CString::new(bytes).map_err(|_| io::Error::new(io::ErrorKind::InvalidInput, "a path or name holds a NUL byte"))
    }

    pub fn get(path: &Path, name: &str) -> io::Result<Option<Vec<u8>>> {
        let path = c_string(path.as_os_str().as_bytes())?;
        let name = c_string(name.as_bytes())?;
        loop {
            let size = unsafe { libc::getxattr(path.as_ptr(), name.as_ptr(), std::ptr::null_mut(), 0, 0, 0) };
            if size < 0 {
                return missing_or(io::Error::last_os_error());
            }
            let mut buffer = vec![0u8; size as usize];
            let read = unsafe { libc::getxattr(path.as_ptr(), name.as_ptr(), buffer.as_mut_ptr().cast(), buffer.len(), 0, 0) };
            if read < 0 {
                let e = io::Error::last_os_error();
                if e.raw_os_error() == Some(libc::ERANGE) {
                    continue; // it grew between the two reads
                }
                return missing_or(e);
            }
            buffer.truncate(read as usize);
            return Ok(Some(buffer));
        }
    }

    pub fn set(path: &Path, name: &str, value: &[u8]) -> io::Result<()> {
        let path = c_string(path.as_os_str().as_bytes())?;
        let name = c_string(name.as_bytes())?;
        if unsafe { libc::setxattr(path.as_ptr(), name.as_ptr(), value.as_ptr().cast(), value.len(), 0, 0) } != 0 {
            return Err(io::Error::last_os_error());
        }
        Ok(())
    }

    fn missing_or(e: io::Error) -> io::Result<Option<Vec<u8>>> {
        if e.raw_os_error() == Some(libc::ENOATTR) {
            Ok(None)
        } else {
            Err(e)
        }
    }
}

const MANIFEST_HEADER: &str = "pkgmanifest 1";
const DELTA_HEADER: &str = "pkgdelta 1";

/// A SHA-256 digest.
#[derive(Clone, Copy, PartialEq, Eq, Hash)]
pub struct Sha256Hash(pub [u8; 32]);

impl Sha256Hash {
    /// Hashes a byte slice.
    pub fn of(bytes: &[u8]) -> Self {
        Self(Sha256::digest(bytes).into())
    }

    /// Parses exactly 64 lowercase hex digits.
    pub fn parse_hex(text: &str) -> Option<Self> {
        let bytes = text.as_bytes();
        if bytes.len() != 64 {
            return None;
        }
        let mut out = [0u8; 32];
        for (i, pair) in bytes.chunks_exact(2).enumerate() {
            out[i] = (hex_digit(pair[0])? << 4) | hex_digit(pair[1])?;
        }
        Some(Self(out))
    }
}

impl From<[u8; 32]> for Sha256Hash {
    fn from(value: [u8; 32]) -> Self {
        Self(value)
    }
}

impl fmt::Display for Sha256Hash {
    fn fmt(&self, f: &mut fmt::Formatter<'_>) -> fmt::Result {
        for b in self.0 {
            write!(f, "{:02x}", b)?;
        }
        Ok(())
    }
}

impl fmt::Debug for Sha256Hash {
    fn fmt(&self, f: &mut fmt::Formatter<'_>) -> fmt::Result {
        fmt::Display::fmt(self, f)
    }
}

fn hex_digit(c: u8) -> Option<u8> {
    match c {
        b'0'..=b'9' => Some(c - b'0'),
        b'a'..=b'f' => Some(c - b'a' + 10),
        _ => None,
    }
}

/// One file of a manifest.
#[derive(Clone, Debug, PartialEq, Eq)]
pub struct FileEntry {
    /// SHA-256 of the file's contents.
    pub sha256: Sha256Hash,
    /// Size of the file in bytes.
    pub size: u64,
    /// Path relative to `lib/app/`, forward slashes.
    pub path: String,
}

/// The files of one version of an app, sorted by the ordinal order of their paths.
#[derive(Clone, Debug, PartialEq, Eq)]
pub struct FileManifest {
    entries: Vec<FileEntry>,
}

impl FileManifest {
    /// Parses `sq.manifest`, rejecting anything outside the format: a bad header, hash or size, unsorted or
    /// duplicate paths, unsafe paths, a path that is also another path's directory, or a missing final newline.
    pub fn parse(bytes: &[u8]) -> Result<Self, Error> {
        let text = std::str::from_utf8(bytes).map_err(|_| invalid("pkg.manifest is not UTF-8"))?;
        let body = text
            .strip_suffix('\n')
            .ok_or_else(|| invalid("pkg.manifest does not end with a newline"))?;
        let mut lines = body.split('\n');
        if lines.next() != Some(MANIFEST_HEADER) {
            return Err(invalid("pkg.manifest does not start with 'pkgmanifest 1'"));
        }

        let mut entries: Vec<FileEntry> = Vec::new();
        for (i, line) in lines.enumerate() {
            let line_no = i + 2;
            let mut fields = line.splitn(3, '\t');
            let (hash, size, path) = match (fields.next(), fields.next(), fields.next()) {
                (Some(h), Some(s), Some(p)) => (h, s, p),
                _ => return Err(invalid(format!("pkg.manifest line {line_no} does not have three fields"))),
            };
            let sha256 = Sha256Hash::parse_hex(hash).ok_or_else(|| invalid(format!("pkg.manifest line {line_no} has a bad SHA-256 '{hash}'")))?;
            if size.is_empty() || !size.bytes().all(|b| b.is_ascii_digit()) || (size.len() > 1 && size.starts_with('0')) {
                return Err(invalid(format!("pkg.manifest line {line_no} has a bad size '{size}'")));
            }
            let size: u64 = size
                .parse()
                .map_err(|_| invalid(format!("pkg.manifest line {line_no} has a bad size '{size}'")))?;
            validate_relative_path(path).map_err(|e| invalid(format!("pkg.manifest line {line_no}: {e}")))?;
            if path == MANIFEST_FILE_NAME || path == DELTA_FILE_NAME {
                return Err(invalid(format!("pkg.manifest lists '{path}'")));
            }
            if let Some(prev) = entries.last() {
                if prev.path.as_bytes() >= path.as_bytes() {
                    return Err(invalid(format!("pkg.manifest is not sorted or has a duplicate at '{path}'")));
                }
            }
            entries.push(FileEntry {
                sha256,
                size,
                path: path.to_string(),
            });
        }

        let manifest = Self { entries };
        manifest.check_no_file_is_a_directory()?;
        Ok(manifest)
    }

    fn check_no_file_is_a_directory(&self) -> Result<(), Error> {
        for entry in &self.entries {
            let mut prefix = entry.path.as_str();
            while let Some(slash) = prefix.rfind('/') {
                prefix = &prefix[..slash];
                if self.get(prefix).is_some() {
                    return Err(invalid(format!(
                        "pkg.manifest lists '{prefix}' as a file and as the folder of '{}'",
                        entry.path
                    )));
                }
            }
        }
        Ok(())
    }

    /// The files, sorted by path.
    pub fn entries(&self) -> &[FileEntry] {
        &self.entries
    }

    /// The entry for a path, if listed.
    pub fn get(&self, path: &str) -> Option<&FileEntry> {
        self.entries
            .binary_search_by(|e| e.path.as_bytes().cmp(path.as_bytes()))
            .ok()
            .map(|i| &self.entries[i])
    }

    /// Total size of the listed files in bytes.
    pub fn total_size(&self) -> u64 {
        self.entries.iter().map(|e| e.size).sum()
    }
}

/// The header of a delta package: which version it applies to.
#[derive(Clone, Debug, PartialEq, Eq)]
pub struct DeltaHeader {
    /// SHA-256 of the base version's `sq.manifest` bytes.
    pub base_manifest_sha256: Sha256Hash,
}

impl DeltaHeader {
    /// Parses `sq.delta`: `sqdelta 1`, then `base\t<sha256>`, with or without a final newline.
    pub fn parse(bytes: &[u8]) -> Result<Self, Error> {
        let text = std::str::from_utf8(bytes).map_err(|_| invalid("pkg.delta is not UTF-8"))?;
        let body = text.strip_suffix('\n').unwrap_or(text);
        let mut lines = body.split('\n');
        if lines.next() != Some(DELTA_HEADER) {
            return Err(invalid("pkg.delta does not start with 'pkgdelta 1'"));
        }
        let base = lines
            .next()
            .and_then(|l| l.strip_prefix("base\t"))
            .ok_or_else(|| invalid("pkg.delta has no 'base' line"))?;
        let base_manifest_sha256 = Sha256Hash::parse_hex(base).ok_or_else(|| invalid(format!("pkg.delta has a bad base SHA-256 '{base}'")))?;
        if lines.next().is_some() {
            return Err(invalid("pkg.delta has more than two lines"));
        }
        Ok(Self { base_manifest_sha256 })
    }
}

/// Checks that a manifest or entry path stays inside the folder it is relative to: forward slashes only,
/// no empty, `.` or `..` segments, no leading slash, no drive letters or streams (`:`), no control characters.
pub fn validate_relative_path(path: &str) -> Result<(), Error> {
    if path.is_empty() {
        return Err(invalid("empty path"));
    }
    if path.contains('\\') {
        return Err(invalid(format!("path '{path}' contains a backslash")));
    }
    if path.contains(':') {
        return Err(invalid(format!("path '{path}' contains a colon")));
    }
    if path.chars().any(|c| c.is_control()) {
        return Err(invalid(format!("path '{path}' contains a control character")));
    }
    for segment in path.split('/') {
        if segment.is_empty() || segment == "." || segment == ".." {
            return Err(invalid(format!("path '{path}' is not a plain relative path")));
        }
    }
    Ok(())
}

fn invalid(message: impl Into<String>) -> Error {
    Error::InvalidPackage(message.into())
}

#[cfg(test)]
mod tests {
    use super::*;

    const H1: &str = "0000000000000000000000000000000000000000000000000000000000000001";
    const H2: &str = "abcdef0123456789abcdef0123456789abcdef0123456789abcdef0123456789";

    fn manifest(lines: &[&str]) -> Vec<u8> {
        let mut text = String::from("pkgmanifest 1\n");
        for l in lines {
            text.push_str(l);
            text.push('\n');
        }
        text.into_bytes()
    }

    #[test]
    fn parses_sorted_manifest() {
        let bytes = manifest(&[
            &format!("{H1}\t5\tUpdate.exe"),
            &format!("{H2}\t0\ta/b.txt"),
            &format!("{H1}\t12\tpkg.version"),
        ]);
        let m = FileManifest::parse(&bytes).unwrap();
        assert_eq!(m.entries().len(), 3);
        assert_eq!(m.get("a/b.txt").unwrap().size, 0);
        assert_eq!(m.get("a/b.txt").unwrap().sha256.to_string(), H2);
        assert_eq!(m.get("pkg.version").unwrap().size, 12);
        assert!(m.get("missing").is_none());
        assert_eq!(m.total_size(), 17);
    }

    #[test]
    fn parses_empty_manifest() {
        assert!(FileManifest::parse(b"pkgmanifest 1\n").unwrap().entries().is_empty());
    }

    #[test]
    fn rejects_bad_headers_and_line_ends() {
        assert!(FileManifest::parse(b"pkgmanifest 2\n").is_err());
        assert!(FileManifest::parse(b"\xEF\xBB\xBFpkgmanifest 1\n").is_err());
        assert!(FileManifest::parse(b"pkgmanifest 1").is_err());
        assert!(FileManifest::parse(b"pkgmanifest 1\r\n").is_err());
        assert!(FileManifest::parse(format!("pkgmanifest 1\n{H1}\t1\ta\r\n").as_bytes()).is_err());
        assert!(FileManifest::parse(format!("pkgmanifest 1\n{H1}\t1\ta\n\n").as_bytes()).is_err());
    }

    #[test]
    fn rejects_bad_fields() {
        let upper = H2.to_uppercase();
        for line in [
            format!("{upper}\t1\ta"),
            format!("{}\t1\ta", &H1[1..]),
            format!("{H1}0\t1\ta"),
            format!("{H1}\t\ta"),
            format!("{H1}\t-1\ta"),
            format!("{H1}\t+1\ta"),
            format!("{H1}\t01\ta"),
            format!("{H1}\t1 \ta"),
            format!("{H1}\t99999999999999999999999\ta"),
            format!("{H1}\t1"),
            format!("{H1} 1 a"),
        ] {
            assert!(FileManifest::parse(&manifest(&[&line])).is_err(), "{line}");
        }
    }

    #[test]
    fn rejects_unsorted_and_duplicate_paths() {
        assert!(FileManifest::parse(&manifest(&[&format!("{H1}\t1\tb"), &format!("{H1}\t1\ta")])).is_err());
        assert!(FileManifest::parse(&manifest(&[&format!("{H1}\t1\ta"), &format!("{H1}\t1\ta")])).is_err());
        // ordinal order: 'B' (0x42) sorts before 'a' (0x61)
        assert!(FileManifest::parse(&manifest(&[&format!("{H1}\t1\tB"), &format!("{H1}\t1\ta")])).is_ok());
        assert!(FileManifest::parse(&manifest(&[&format!("{H1}\t1\ta"), &format!("{H1}\t1\tB")])).is_err());
    }

    #[test]
    fn rejects_file_that_is_also_a_folder() {
        let bytes = manifest(&[&format!("{H1}\t1\ta"), &format!("{H1}\t1\ta-b"), &format!("{H1}\t1\ta/b")]);
        assert!(FileManifest::parse(&bytes).is_err());
    }

    #[test]
    fn rejects_unsafe_paths() {
        for path in [
            "../evil",
            "a/../../evil",
            "a/./b",
            "./a",
            "/abs",
            "a//b",
            "a/",
            "a\\b",
            "C:/Windows/evil.dll",
            "C:evil",
            "file.txt:stream",
            "a\0b",
            "a\nb",
            "pkg.manifest",
            "pkg.delta",
        ] {
            let line = format!("{H1}\t1\t{path}");
            assert!(FileManifest::parse(&manifest(&[&line])).is_err(), "{path:?}");
        }
    }

    #[test]
    fn parses_delta_header() {
        let h = DeltaHeader::parse(format!("pkgdelta 1\nbase\t{H2}\n").as_bytes()).unwrap();
        assert_eq!(h.base_manifest_sha256.to_string(), H2);
        assert!(DeltaHeader::parse(format!("pkgdelta 1\nbase\t{H2}").as_bytes()).is_ok());
        assert!(DeltaHeader::parse(format!("pkgdelta 2\nbase\t{H2}\n").as_bytes()).is_err());
        assert!(DeltaHeader::parse(format!("pkgdelta 1\nbase {H2}\n").as_bytes()).is_err());
        assert!(DeltaHeader::parse(format!("pkgdelta 1\nbase\t{}\n", H2.to_uppercase()).as_bytes()).is_err());
        assert!(DeltaHeader::parse(format!("pkgdelta 1\nbase\t{H2}\nextra\n").as_bytes()).is_err());
        assert!(DeltaHeader::parse(b"pkgdelta 1\n").is_err());
    }

    #[test]
    fn hashes_and_formats_sha256() {
        let h = Sha256Hash::of(b"abc");
        assert_eq!(h.to_string(), "ba7816bf8f01cfea414140de5dae2223b00361a396177a9cb410ff61f20015ad");
        assert_eq!(Sha256Hash::parse_hex(&h.to_string()), Some(h));
    }
}
