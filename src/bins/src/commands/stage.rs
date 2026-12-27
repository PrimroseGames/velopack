use crate::shared::{self, fastzip::PositionedFile};
use anyhow::{anyhow, bail, Context, Result};
use pretty_bytes_rust::pretty_bytes;
use rayon::prelude::*;
use sha2::{Digest, Sha256};
use std::{
    collections::{BTreeSet, HashMap},
    fmt, fs,
    io::{self, BufReader, BufWriter, Read, Write},
    path::{Path, PathBuf},
    sync::{
        atomic::{AtomicU64, AtomicUsize, Ordering},
        Condvar, Mutex,
    },
    time::{Duration, Instant},
};
use velopack::{
    file_manifest::{
        read_installed_manifest, validate_relative_path, write_installed_manifest, DeltaHeader, FileEntry, FileManifest, Sha256Hash,
        APP_ENTRY_PREFIX, DELTA_ENTRY_NAME, MANIFEST_ENTRY_NAME, MANIFEST_FILE_NAME, PATCH_ENTRY_PREFIX, SYMLINK_SUFFIX, UPDATER_FILE_NAME,
        VERSION_FILE_NAME,
    },
    locator::{app_version_file, PARTIAL_EXTENSION, STAGED_APP_DIR, STAGED_ROOT_DIR},
};
use walkdir::WalkDir;
use zip::ZipArchive;

const IO_BUFFER: usize = 1024 * 1024;

/// Patches running at once hold at most this much base and output window in memory, unless one alone needs more.
const PATCH_MEMORY_BUDGET: u64 = 1024 * 1024 * 1024;

/// Free space a stage needs beyond the files it writes, as a fixed amount plus a share of those files.
const FREE_SPACE_MARGIN: u64 = 64 * 1024 * 1024;
const FREE_SPACE_MARGIN_DIVISOR: u64 = 10;

const STUB_SUFFIX: &str = "_ExecutionStub.exe";

/// Folder inside the staging folder for intermediate patch results.
const TEMP_DIR: &str = "tmp";

/// What a stage did.
#[derive(Debug, Default, Clone)]
pub struct StageSummary {
    pub files: usize,
    pub copied: usize,
    pub extracted: usize,
    pub patched: usize,
    pub to_root: usize,
    pub skipped: Vec<String>,
    pub bytes_written: u64,
    pub elapsed: Duration,
}

impl fmt::Display for StageSummary {
    fn fmt(&self, f: &mut fmt::Formatter<'_>) -> fmt::Result {
        write!(
            f,
            "{} files: {} copied, {} extracted, {} patched, {} for the install root, {} skipped; {} bytes written in {:.2}s",
            self.files,
            self.copied,
            self.extracted,
            self.patched,
            self.to_root,
            self.skipped.len(),
            self.bytes_written,
            self.elapsed.as_secs_f64()
        )
    }
}

/// Builds the staged update folder `output_dir` for the version the last delta leads to, from an installed app folder
/// (`old_dir`) and a chain of delta packages in version order. `output_dir/app` becomes exactly the new app folder;
/// `output_dir/root` holds the updater and launcher stubs the deltas carry, under the names they take at the install
/// root. Every written file is checked against the final manifest. The folder is built under `<output_dir>.partial`
/// and renamed to `output_dir` last, so `output_dir` exists only once complete. `output_dir` must not exist; a
/// leftover `.partial` folder is replaced. On failure neither is left behind.
pub fn stage<P: AsRef<Path>>(old_dir: &Path, deltas: &[P], output_dir: &Path) -> Result<StageSummary> {
    let started = Instant::now();
    if deltas.is_empty() {
        bail!("No delta packages were given.");
    }
    if !old_dir.is_dir() {
        bail!("Old app folder {:?} does not exist.", old_dir);
    }
    let partial_dir = partial_dir_for(output_dir)?;
    check_output_dir(old_dir, output_dir, &partial_dir)?;
    shared::check_same_volume(output_dir.parent().unwrap_or(output_dir), old_dir)?;

    let chain = Chain::load(old_dir, deltas)?;
    let plan = chain.plan()?;

    remove_leftover(&partial_dir)?;
    check_free_space(&partial_dir, &plan)?;

    fs::create_dir_all(&partial_dir).with_context(|| format!("Failed to create {:?}", partial_dir))?;
    let result = execute(&chain, &plan, &partial_dir).and_then(|summary| {
        fs::rename(&partial_dir, output_dir).with_context(|| format!("Failed to move {:?} to {:?}", partial_dir, output_dir))?;
        Ok(summary)
    });
    if result.is_err() && partial_dir.exists() {
        if let Err(e) = remove_dir_all::remove_dir_all(&partial_dir) {
            error!("Failed to remove the partial output in {:?}: {}", partial_dir, e);
        }
    }
    let mut summary = result?;
    summary.elapsed = started.elapsed();
    info!("Staged {:?}: {}", output_dir, summary);
    Ok(summary)
}

/// The folder a staged update is built in before it is renamed to `output_dir`.
pub fn partial_dir_for(output_dir: &Path) -> Result<PathBuf> {
    let mut name = output_dir
        .file_name()
        .ok_or_else(|| anyhow!("Output {:?} has no folder name.", output_dir))?
        .to_os_string();
    name.push(".");
    name.push(PARTIAL_EXTENSION);
    Ok(output_dir.with_file_name(name))
}

fn check_output_dir(old_dir: &Path, output_dir: &Path, partial_dir: &Path) -> Result<()> {
    if fs::symlink_metadata(output_dir).is_ok() {
        bail!("Output {:?} already exists.", output_dir);
    }
    let old = fs::canonicalize(old_dir)?;
    for path in [output_dir, partial_dir] {
        let out = canonicalize_existing_prefix(path)?;
        if out.starts_with(&old) || old.starts_with(&out) {
            bail!("Output folder {:?} overlaps the old app folder {:?}.", path, old_dir);
        }
    }
    Ok(())
}

/// Removes what an interrupted stage left at `partial_dir`.
fn remove_leftover(partial_dir: &Path) -> Result<()> {
    let Ok(meta) = fs::symlink_metadata(partial_dir) else {
        return Ok(());
    };
    info!("Removing the unfinished staging folder {:?}", partial_dir);
    if meta.is_dir() {
        remove_dir_all::remove_dir_all(partial_dir)
    } else {
        fs::remove_file(partial_dir)
    }
    .with_context(|| format!("Failed to remove {:?}", partial_dir))
}

fn check_free_space(partial_dir: &Path, plan: &Plan) -> Result<()> {
    let files: u64 = plan.jobs.iter().map(|j| j.entry.size).sum();
    let required = files + files / FREE_SPACE_MARGIN_DIVISOR + FREE_SPACE_MARGIN;
    let volume = existing_ancestor(partial_dir)?;
    match shared::available_space(&volume) {
        Some(free) if free < required => bail!(
            "There is not enough free disk space to stage the update in {:?}: it needs {}, {} is free.",
            volume,
            pretty_bytes(required, None),
            pretty_bytes(free, None)
        ),
        Some(free) => info!(
            "Staging needs {} and {} is free in {:?}.",
            pretty_bytes(required, None),
            pretty_bytes(free, None),
            volume
        ),
        None => warn!("Unable to read the free disk space in {:?}, staging without checking it.", volume),
    }
    Ok(())
}

fn absolute(path: &Path) -> Result<PathBuf> {
    Ok(if path.is_absolute() {
        path.to_path_buf()
    } else {
        std::env::current_dir()?.join(path)
    })
}

fn existing_ancestor(path: &Path) -> Result<PathBuf> {
    let absolute = absolute(path)?;
    let mut existing = absolute.as_path();
    while !existing.exists() {
        existing = existing.parent().ok_or_else(|| anyhow!("{:?} has no existing ancestor", path))?;
    }
    Ok(existing.to_path_buf())
}

/// Canonicalizes the deepest existing ancestor of a path that may not exist yet, then appends the rest.
fn canonicalize_existing_prefix(path: &Path) -> Result<PathBuf> {
    let absolute = absolute(path)?;
    let existing = existing_ancestor(&absolute)?;
    let rest = absolute.strip_prefix(&existing)?;
    Ok(fs::canonicalize(&existing)?.join(rest))
}

fn join_relative(root: &Path, relative: &str) -> PathBuf {
    let mut path = root.to_path_buf();
    for segment in relative.split('/') {
        path.push(segment);
    }
    path
}

/// The path of the link a symlink entry stands for, or None if `path` is a plain file.
fn link_path(path: &str) -> Option<&str> {
    path.strip_suffix(SYMLINK_SUFFIX)
}

/// Reads an installed symbolic link as the entry text a package holds for it: its target with `/` separators, and a
/// trailing `/` when it points at a folder.
fn read_link_entry(path: &Path) -> io::Result<Vec<u8>> {
    let target = fs::read_link(path)?;
    let mut text = target.to_string_lossy().replace('\\', "/");
    if fs::metadata(path).is_ok_and(|m| m.is_dir()) {
        text.push('/');
    }
    Ok(text.into_bytes())
}

/// Reads an installed file, or the link a symlink entry stands for.
fn read_installed(old_dir: &Path, path: &str) -> io::Result<Vec<u8>> {
    match link_path(path) {
        Some(link) => read_link_entry(&join_relative(old_dir, link)),
        None => fs::read(join_relative(old_dir, path)),
    }
}

/// Creates the link a symlink entry stands for. The entry text is its target, with a trailing `/` for a folder.
#[cfg(unix)]
fn create_link(link: &Path, entry: &[u8]) -> Result<()> {
    let text = std::str::from_utf8(entry).map_err(|_| anyhow!("The target of link {:?} is not UTF-8.", link))?;
    let target = text.trim_end_matches('/');
    if target.is_empty() || target.starts_with('/') {
        bail!("Link {:?} has the target '{}', which is not a relative path.", link, text);
    }
    std::os::unix::fs::symlink(target, link).with_context(|| format!("Failed to create link {:?}", link))
}

#[cfg(windows)]
fn create_link(link: &Path, _entry: &[u8]) -> Result<()> {
    bail!("Link {:?} cannot be staged: packages made on Windows read links through.", link)
}

/// The name a package file takes at the install root: the updater, and launcher stubs without their suffix. An
/// installed app folder holds neither.
fn root_name(path: &str) -> Option<String> {
    if path == UPDATER_FILE_NAME {
        return Some(UPDATER_FILE_NAME.to_string());
    }
    let file_name = path.rsplit('/').next().unwrap_or(path);
    file_name.ends_with(STUB_SUFFIX).then(|| file_name.replace(STUB_SUFFIX, ".exe"))
}

#[derive(Clone, Copy, PartialEq, Eq, Debug)]
enum CarriedKind {
    Whole,
    Patch,
}

#[derive(Clone, Copy, Debug)]
struct Carried {
    kind: CarriedKind,
    index: usize,
}

struct Delta {
    path: PathBuf,
    archive: ZipArchive<PositionedFile>,
    manifest: FileManifest,
    manifest_bytes: Vec<u8>,
    carried: HashMap<String, Carried>,
}

impl Delta {
    fn load(path: &Path) -> Result<Self> {
        let archive = ZipArchive::new(PositionedFile::open(path)?)?;
        if archive.has_duplicate_names() {
            bail!("has duplicate entry names");
        }
        let manifest_bytes = read_named_entry(&archive, MANIFEST_ENTRY_NAME)?;
        let manifest = FileManifest::parse(&manifest_bytes)?;

        let mut carried = HashMap::new();
        for index in 0..archive.len() {
            let entry = archive.by_index_data(index)?;
            let name = entry.name()?.into_owned();
            if entry.is_dir() || name.ends_with('/') || name == MANIFEST_ENTRY_NAME || name == DELTA_ENTRY_NAME {
                continue;
            }
            let (kind, relative) = if let Some(r) = name.strip_prefix(APP_ENTRY_PREFIX) {
                (CarriedKind::Whole, r)
            } else if let Some(r) = name.strip_prefix(PATCH_ENTRY_PREFIX) {
                (CarriedKind::Patch, r)
            } else if name.starts_with("lib/") {
                bail!("has an unexpected entry '{name}'");
            } else {
                continue;
            };
            validate_relative_path(relative).with_context(|| format!("entry '{name}'"))?;
            let listed = manifest
                .get(relative)
                .ok_or_else(|| anyhow!("carries '{name}', which its manifest does not list"))?;
            if kind == CarriedKind::Whole && entry.size() != listed.size {
                bail!("entry '{name}' is {} bytes, its manifest says {}", entry.size(), listed.size);
            }
            if kind == CarriedKind::Patch && (relative == VERSION_FILE_NAME || root_name(relative).is_some()) {
                bail!("patches '{relative}', which is only ever carried whole");
            }
            if carried.insert(relative.to_string(), Carried { kind, index }).is_some() {
                bail!("carries '{relative}' more than once");
            }
        }

        Ok(Self {
            path: path.to_path_buf(),
            archive,
            manifest,
            manifest_bytes,
            carried,
        })
    }
}

fn read_named_entry(archive: &ZipArchive<PositionedFile>, name: &str) -> Result<Vec<u8>> {
    let index = archive.index_for_name(name).ok_or_else(|| anyhow!("has no '{name}'"))?;
    let mut archive = archive.clone();
    let mut entry = archive.by_index(index)?;
    let mut bytes = Vec::with_capacity(entry.size() as usize);
    entry.read_to_end(&mut bytes)?;
    Ok(bytes)
}

/// Where a version of a file comes from.
#[derive(Debug)]
enum Source {
    Old,
    Whole { delta: usize, index: usize },
    Patch { delta: usize, index: usize, base: Box<Source> },
}

impl Source {
    fn patch_depth(&self) -> usize {
        match self {
            Source::Patch { base, .. } => 1 + base.patch_depth(),
            _ => 0,
        }
    }
}

/// Where a staged file is written.
#[derive(Debug, Clone, PartialEq, Eq)]
enum Destination {
    /// The new app folder, at the file's manifest path.
    App,
    /// The install root, under this name.
    Root(String),
    /// A symbolic link in the new app folder, at this path.
    Link(String),
}

struct Job<'a> {
    entry: &'a FileEntry,
    source: Source,
    destination: Destination,
    /// Bytes of base and output a patch chain holds in memory at its peak.
    patch_memory: u64,
}

struct Plan<'a> {
    jobs: Vec<Job<'a>>,
    skipped: Vec<String>,
}

struct Chain {
    old_dir: PathBuf,
    old_manifest: Option<FileManifest>,
    deltas: Vec<Delta>,
}

impl Chain {
    fn load<P: AsRef<Path>>(old_dir: &Path, delta_paths: &[P]) -> Result<Self> {
        let mut deltas = Vec::with_capacity(delta_paths.len());
        let mut headers = Vec::with_capacity(delta_paths.len());
        for path in delta_paths {
            let path = path.as_ref();
            let delta = Delta::load(path).with_context(|| format!("Delta package {:?}", path))?;
            let header_bytes = read_named_entry(&delta.archive, DELTA_ENTRY_NAME).with_context(|| format!("Delta package {:?}", path))?;
            headers.push(DeltaHeader::parse(&header_bytes).with_context(|| format!("Delta package {:?}", path))?);
            deltas.push(delta);
        }

        let installed = read_installed_manifest(old_dir).with_context(|| format!("Failed to read the file manifest of {:?}", old_dir))?;
        let old_manifest = if let Some(bytes) = installed {
            let hash = Sha256Hash::of(&bytes);
            if hash != headers[0].base_manifest_sha256 {
                bail!(
                    "Delta package {:?} applies to the version whose manifest hashes to {}, but the installed manifest hashes to {}.",
                    deltas[0].path,
                    headers[0].base_manifest_sha256,
                    hash
                );
            }
            Some(FileManifest::parse(&bytes).with_context(|| format!("The installed manifest of {:?}", old_dir))?)
        } else {
            info!("{:?} has no file manifest; the base of the first delta is not checked.", old_dir);
            None
        };

        for i in 1..deltas.len() {
            let previous = Sha256Hash::of(&deltas[i - 1].manifest_bytes);
            if headers[i].base_manifest_sha256 != previous {
                bail!(
                    "Delta package {:?} does not follow {:?}: its base manifest hashes to {}, the previous delta's to {}.",
                    deltas[i].path,
                    deltas[i - 1].path,
                    headers[i].base_manifest_sha256,
                    previous
                );
            }
        }

        Ok(Self {
            old_dir: old_dir.to_path_buf(),
            old_manifest,
            deltas,
        })
    }

    fn final_manifest(&self) -> &FileManifest {
        &self.deltas.last().unwrap().manifest
    }

    /// The manifest of a version: 0 is the installed one, `k` the one delta `k - 1` leads to.
    fn manifest_at(&self, version: usize) -> Option<&FileManifest> {
        if version == 0 {
            self.old_manifest.as_ref()
        } else {
            Some(&self.deltas[version - 1].manifest)
        }
    }

    fn plan(&self) -> Result<Plan<'_>> {
        let final_manifest = self.final_manifest();
        check_no_case_collisions(final_manifest)?;

        let mut jobs = Vec::with_capacity(final_manifest.entries().len());
        let mut skipped = Vec::new();
        let mut root_names: HashMap<String, &str> = HashMap::new();
        for entry in final_manifest.entries() {
            let source = self.resolve(&entry.path, self.deltas.len())?;
            let destination = match root_name(&entry.path) {
                Some(name) => {
                    if let Source::Old = source {
                        info!("Skipping '{}': unchanged, and it lives at the install root.", entry.path);
                        skipped.push(entry.path.clone());
                        continue;
                    }
                    if let Some(other) = root_names.insert(name.to_lowercase(), &entry.path) {
                        bail!(
                            "The new version's '{}' and '{}' both go to the install root as '{}'.",
                            other,
                            entry.path,
                            name
                        );
                    }
                    Destination::Root(name)
                }
                None if link_path(&entry.path).is_some() => {
                    let link = link_path(&entry.path).unwrap_or_default();
                    if let Source::Old = source {
                        match read_link_entry(&join_relative(&self.old_dir, link)) {
                            Ok(text) if text.len() as u64 == entry.size => {}
                            Ok(text) => bail!(
                                "Installed link '{}' points at '{}', the new version expects it unchanged.",
                                link,
                                String::from_utf8_lossy(&text)
                            ),
                            Err(_) => bail!("Installed link '{}' is missing, and no delta carries it.", link),
                        }
                    }
                    Destination::Link(link.to_string())
                }
                None => {
                    if let Source::Old = source {
                        let old_path = join_relative(&self.old_dir, &entry.path);
                        match fs::metadata(&old_path) {
                            Ok(meta) if meta.is_file() => {
                                if meta.len() != entry.size {
                                    bail!(
                                        "Installed file '{}' is {} bytes, the new version expects it unchanged at {} bytes.",
                                        entry.path,
                                        meta.len(),
                                        entry.size
                                    );
                                }
                            }
                            _ => bail!("Installed file '{}' is missing, and no delta carries it.", entry.path),
                        }
                    }
                    Destination::App
                }
            };
            let patch_memory = self.patch_memory(&entry.path, &source)?;
            jobs.push(Job {
                entry,
                source,
                destination,
                patch_memory,
            });
        }

        jobs.sort_by_key(|j| std::cmp::Reverse(j.entry.size));
        Ok(Plan { jobs, skipped })
    }

    /// Finds where `path` at `version` comes from, walking back through the deltas.
    fn resolve(&self, path: &str, version: usize) -> Result<Source> {
        if version == 0 {
            return Ok(Source::Old);
        }
        let delta = &self.deltas[version - 1];
        let previous = self.manifest_at(version - 1);
        match delta.carried.get(path) {
            Some(Carried {
                kind: CarriedKind::Whole,
                index,
            }) => Ok(Source::Whole {
                delta: version - 1,
                index: *index,
            }),
            Some(Carried {
                kind: CarriedKind::Patch,
                index,
            }) => {
                if let Some(previous) = previous {
                    if previous.get(path).is_none() {
                        bail!("Delta package {:?} patches '{}', which its base version does not have.", delta.path, path);
                    }
                }
                let base = self.resolve(path, version - 1)?;
                Ok(Source::Patch {
                    delta: version - 1,
                    index: *index,
                    base: Box::new(base),
                })
            }
            None => {
                if let Some(previous) = previous {
                    let now = delta
                        .manifest
                        .get(path)
                        .ok_or_else(|| anyhow!("'{path}' is not listed in {:?}", delta.path))?;
                    match previous.get(path) {
                        Some(before) if before.sha256 == now.sha256 && before.size == now.size => {}
                        Some(_) => bail!("Delta package {:?} changes '{}' but carries nothing for it.", delta.path, path),
                        None => bail!("Delta package {:?} adds '{}' but does not carry it.", delta.path, path),
                    }
                }
                self.resolve(path, version - 1)
            }
        }
    }

    fn expected_at(&self, path: &str, version: usize) -> Option<&FileEntry> {
        self.manifest_at(version).and_then(|m| m.get(path))
    }

    fn size_at(&self, path: &str, version: usize) -> Result<u64> {
        if let Some(entry) = self.expected_at(path, version) {
            return Ok(entry.size);
        }
        if let Some(link) = link_path(path) {
            return Ok(read_link_entry(&join_relative(&self.old_dir, link))
                .with_context(|| format!("Installed link '{}', the base of a patch, is missing.", link))?
                .len() as u64);
        }
        let old_path = join_relative(&self.old_dir, path);
        Ok(fs::metadata(&old_path)
            .with_context(|| format!("Installed file '{}', the base of a patch, is missing.", path))?
            .len())
    }

    fn patch_memory(&self, path: &str, source: &Source) -> Result<u64> {
        match source {
            Source::Patch { delta, base, .. } => {
                let here = self.size_at(path, *delta)? + self.size_at(path, delta + 1)?;
                Ok(here.max(self.patch_memory(path, base)?))
            }
            _ => Ok(0),
        }
    }
}

/// Paths that differ only in case would land on one file on a case-insensitive file system.
fn check_no_case_collisions(manifest: &FileManifest) -> Result<()> {
    if !cfg!(any(windows, target_os = "macos")) {
        return Ok(());
    }
    let mut seen = HashMap::with_capacity(manifest.entries().len());
    for entry in manifest.entries() {
        if let Some(other) = seen.insert(entry.path.to_lowercase(), &entry.path) {
            bail!("The new version lists '{}' and '{}', which are the same file here.", other, entry.path);
        }
    }
    Ok(())
}

struct MemoryBudget {
    limit: u64,
    used: Mutex<u64>,
    freed: Condvar,
}

struct MemoryPermit<'a> {
    budget: &'a MemoryBudget,
    amount: u64,
}

impl MemoryBudget {
    fn new(limit: u64) -> Self {
        Self {
            limit,
            used: Mutex::new(0),
            freed: Condvar::new(),
        }
    }

    fn acquire(&self, amount: u64) -> MemoryPermit<'_> {
        let mut used = self.used.lock().unwrap_or_else(|e| e.into_inner());
        while *used > 0 && *used + amount > self.limit {
            used = self.freed.wait(used).unwrap_or_else(|e| e.into_inner());
        }
        *used += amount;
        MemoryPermit { budget: self, amount }
    }
}

impl Drop for MemoryPermit<'_> {
    fn drop(&mut self) {
        let mut used = self.budget.used.lock().unwrap_or_else(|e| e.into_inner());
        *used -= self.amount;
        self.budget.freed.notify_all();
    }
}

struct HashingWriter<W: Write> {
    inner: W,
    hasher: Sha256,
    len: u64,
}

impl<W: Write> HashingWriter<W> {
    fn new(inner: W) -> Self {
        Self {
            inner,
            hasher: Sha256::new(),
            len: 0,
        }
    }
}

impl<W: Write> Write for HashingWriter<W> {
    fn write(&mut self, buf: &[u8]) -> io::Result<usize> {
        let n = self.inner.write(buf)?;
        self.hasher.update(&buf[..n]);
        self.len += n as u64;
        Ok(n)
    }

    fn flush(&mut self) -> io::Result<()> {
        self.inner.flush()
    }
}

/// A new file that hashes what is written to it.
struct OutputFile {
    writer: BufWriter<HashingWriter<fs::File>>,
}

impl OutputFile {
    fn create(path: &Path) -> Result<Self> {
        let file = fs::File::create(path).with_context(|| format!("Failed to create {:?}", path))?;
        Ok(Self {
            writer: BufWriter::with_capacity(IO_BUFFER, HashingWriter::new(file)),
        })
    }

    fn finish(self) -> Result<(Sha256Hash, u64)> {
        let hashing = self.writer.into_inner().map_err(|e| e.into_error())?;
        let hash: [u8; 32] = hashing.hasher.finalize().into();
        Ok((Sha256Hash(hash), hashing.len))
    }
}

fn verify(path: &str, expected: &FileEntry, hash: Sha256Hash, len: u64, what: &str) -> Result<()> {
    if len != expected.size {
        bail!("{} '{}' is {} bytes, expected {}.", what, path, len, expected.size);
    }
    if hash != expected.sha256 {
        bail!("{} '{}' has SHA-256 {}, expected {}.", what, path, hash, expected.sha256);
    }
    Ok(())
}

#[derive(Default)]
struct Counters {
    copied: AtomicUsize,
    extracted: AtomicUsize,
    patched: AtomicUsize,
    bytes: AtomicU64,
    temp_files: AtomicUsize,
}

struct Executor<'a> {
    chain: &'a Chain,
    app_dir: PathBuf,
    root_dir: PathBuf,
    temp_dir: PathBuf,
    budget: MemoryBudget,
    counters: Counters,
}

fn execute(chain: &Chain, plan: &Plan, staging_dir: &Path) -> Result<StageSummary> {
    let app_dir = staging_dir.join(STAGED_APP_DIR);
    let root_dir = staging_dir.join(STAGED_ROOT_DIR);
    let temp_dir = staging_dir.join(TEMP_DIR);

    fs::create_dir(&app_dir)?;
    let to_root = plan.jobs.iter().filter(|j| matches!(j.destination, Destination::Root(_))).count();
    if to_root > 0 {
        fs::create_dir(&root_dir)?;
    }
    let needs_temp = plan.jobs.iter().any(|j| j.source.patch_depth() > 1);
    if needs_temp {
        fs::create_dir(&temp_dir)?;
    }

    let mut folders = BTreeSet::new();
    for job in &plan.jobs {
        let in_app = match &job.destination {
            Destination::App => Some(job.entry.path.as_str()),
            Destination::Link(link) => Some(link.as_str()),
            Destination::Root(_) => None,
        };
        if let Some((parent, _)) = in_app.and_then(|p| p.rsplit_once('/')) {
            folders.insert(parent);
        }
    }
    for folder in folders {
        fs::create_dir_all(join_relative(&app_dir, folder))?;
    }

    let executor = Executor {
        chain,
        app_dir,
        root_dir,
        temp_dir,
        budget: MemoryBudget::new(PATCH_MEMORY_BUDGET),
        counters: Counters::default(),
    };
    plan.jobs.par_iter().try_for_each(|job| executor.run(job))?;

    if needs_temp {
        fs::remove_dir_all(&executor.temp_dir)?;
    }
    write_installed_manifest(&executor.app_dir, &chain.deltas.last().unwrap().manifest_bytes)
        .with_context(|| format!("Failed to store the file manifest of {:?}", executor.app_dir))?;
    check_output_tree(staging_dir, plan)?;
    check_version_manifest(&executor.app_dir)?;

    let c = &executor.counters;
    Ok(StageSummary {
        files: plan.jobs.len(),
        copied: c.copied.load(Ordering::Relaxed),
        extracted: c.extracted.load(Ordering::Relaxed),
        patched: c.patched.load(Ordering::Relaxed),
        to_root,
        skipped: plan.skipped.clone(),
        bytes_written: c.bytes.load(Ordering::Relaxed),
        elapsed: Duration::ZERO,
    })
}

/// The staging folder must hold exactly the planned files and links, plus the manifest where it is a file.
fn check_output_tree(staging_dir: &Path, plan: &Plan) -> Result<()> {
    // each expected path, and whether it is a link
    let mut expected: HashMap<String, bool> = plan
        .jobs
        .iter()
        .map(|j| match &j.destination {
            Destination::App => (format!("{}/{}", STAGED_APP_DIR, j.entry.path), false),
            Destination::Root(name) => (format!("{}/{}", STAGED_ROOT_DIR, name), false),
            Destination::Link(link) => (format!("{}/{}", STAGED_APP_DIR, link), true),
        })
        .collect();
    if cfg!(not(target_os = "macos")) {
        expected.insert(format!("{}/{}", STAGED_APP_DIR, MANIFEST_FILE_NAME), false);
    }
    let mut found = 0usize;
    for entry in WalkDir::new(staging_dir).min_depth(1).follow_links(false) {
        let entry = entry?;
        if entry.file_type().is_dir() {
            continue;
        }
        let relative = entry.path().strip_prefix(staging_dir)?;
        let relative = relative
            .components()
            .map(|c| c.as_os_str().to_string_lossy())
            .collect::<Vec<_>>()
            .join("/");
        let kind_matches = match expected.get(&relative) {
            Some(true) => entry.file_type().is_symlink(),
            Some(false) => entry.file_type().is_file(),
            None => false,
        };
        if !kind_matches {
            bail!("The output holds '{}', which the new version does not list.", relative);
        }
        found += 1;
    }
    if found != expected.len() {
        bail!("The output holds {} files, the new version lists {}.", found, expected.len());
    }
    Ok(())
}

/// Applying a staged update reads the new version from its app folder's `pkg.version`, so it must be there and parse.
fn check_version_manifest(app_dir: &Path) -> Result<()> {
    let path = app_version_file(app_dir);
    let text = fs::read_to_string(&path).with_context(|| format!("The new version has no readable {}", VERSION_FILE_NAME))?;
    let manifest =
        velopack::bundle::read_manifest_from_string(&text).with_context(|| format!("The new version's {} does not parse", VERSION_FILE_NAME))?;
    info!("Staged {} {}.", manifest.id, manifest.version);
    Ok(())
}

impl Executor<'_> {
    fn destination_path(&self, job: &Job) -> PathBuf {
        match &job.destination {
            Destination::App => join_relative(&self.app_dir, &job.entry.path),
            Destination::Root(name) => self.root_dir.join(name),
            Destination::Link(link) => join_relative(&self.app_dir, link),
        }
    }

    fn run(&self, job: &Job) -> Result<()> {
        if let Destination::Link(_) = &job.destination {
            return self.run_link(job);
        }
        let path = &job.entry.path;
        let destination = self.destination_path(job);
        let mut out = OutputFile::create(&destination)?;
        match &job.source {
            Source::Old => {
                self.copy_unchanged(path, &mut out)
                    .with_context(|| format!("Failed to copy '{}'", path))?;
                let (hash, len) = out.finish()?;
                verify(path, job.entry, hash, len, "Installed file")?;
                self.counters.copied.fetch_add(1, Ordering::Relaxed);
            }
            Source::Whole { delta, index } => {
                self.extract(*delta, *index, &mut out.writer)
                    .with_context(|| format!("Failed to extract '{}'", path))?;
                let (hash, len) = out.finish()?;
                verify(path, job.entry, hash, len, "Extracted file")?;
                self.counters.extracted.fetch_add(1, Ordering::Relaxed);
            }
            Source::Patch { delta, index, base } => {
                let _permit = self.budget.acquire(job.patch_memory);
                let dict = self.materialize(path, base, *delta)?;
                self.apply_patch(*delta, *index, &dict, job.entry.size, &mut out.writer)
                    .with_context(|| format!("Failed to patch '{}'", path))?;
                drop(dict);
                let (hash, len) = out.finish()?;
                verify(path, job.entry, hash, len, "Patched file")?;
                self.counters.patched.fetch_add(1, Ordering::Relaxed);
            }
        }
        // a full package extracts every file with mode 755, and a staged update matches it
        #[cfg(unix)]
        {
            use std::os::unix::fs::PermissionsExt;
            fs::set_permissions(&destination, fs::Permissions::from_mode(0o755))
                .with_context(|| format!("Failed to set the mode of {:?}", destination))?;
        }
        self.counters.bytes.fetch_add(job.entry.size, Ordering::Relaxed);
        Ok(())
    }

    /// Builds a link's entry text the way a file's contents are built, checks it, and creates the link.
    fn run_link(&self, job: &Job) -> Result<()> {
        let path = &job.entry.path;
        let (bytes, counter, what) = match &job.source {
            Source::Old => (
                read_installed(&self.chain.old_dir, path).with_context(|| format!("Failed to read the installed link '{}'", path))?,
                &self.counters.copied,
                "Installed link",
            ),
            Source::Whole { delta, index } => {
                let mut bytes = Vec::with_capacity(job.entry.size as usize);
                self.extract(*delta, *index, &mut bytes)
                    .with_context(|| format!("Failed to extract '{}'", path))?;
                (bytes, &self.counters.extracted, "Extracted link")
            }
            Source::Patch { delta, index, base } => {
                let dict = self.materialize(path, base, *delta)?;
                let mut bytes = Vec::with_capacity(job.entry.size as usize);
                self.apply_patch(*delta, *index, &dict, job.entry.size, &mut bytes)
                    .with_context(|| format!("Failed to patch '{}'", path))?;
                (bytes, &self.counters.patched, "Patched link")
            }
        };
        verify(path, job.entry, Sha256Hash::of(&bytes), bytes.len() as u64, what)?;
        create_link(&self.destination_path(job), &bytes)?;
        counter.fetch_add(1, Ordering::Relaxed);
        self.counters.bytes.fetch_add(job.entry.size, Ordering::Relaxed);
        Ok(())
    }

    /// Copies an unchanged installed file into the output; the one place to switch to linking.
    fn copy_unchanged(&self, path: &str, out: &mut OutputFile) -> Result<()> {
        let mut source = fs::File::open(join_relative(&self.chain.old_dir, path))?;
        io::copy(&mut source, &mut out.writer)?;
        Ok(())
    }

    fn extract<W: Write>(&self, delta: usize, index: usize, out: &mut W) -> Result<u64> {
        let mut archive = self.chain.deltas[delta].archive.clone();
        let mut entry = archive.by_index(index)?;
        Ok(io::copy(&mut entry, out)?)
    }

    fn apply_patch<W: Write>(&self, delta: usize, index: usize, dict: &[u8], output_size: u64, out: &mut W) -> Result<u64> {
        let mut archive = self.chain.deltas[delta].archive.clone();
        let entry = archive.by_index(index)?;
        let mut decoder = zstd::stream::read::Decoder::with_ref_prefix(BufReader::with_capacity(IO_BUFFER, entry), dict)?;
        decoder.window_log_max(patch_window_log_max(dict.len() as u64, output_size))?;
        Ok(io::copy(&mut decoder, out)?)
    }

    /// Reads `path` as it is at `version` into memory, to serve as a patch's base, checking it where its hash is known.
    fn materialize(&self, path: &str, source: &Source, version: usize) -> Result<Vec<u8>> {
        let expected = self.chain.expected_at(path, version);
        match source {
            Source::Old => {
                let bytes = read_installed(&self.chain.old_dir, path)
                    .with_context(|| format!("Failed to read installed file '{}', the base of a patch", path))?;
                if let Some(expected) = expected {
                    verify(path, expected, Sha256Hash::of(&bytes), bytes.len() as u64, "Installed file")?;
                }
                Ok(bytes)
            }
            Source::Whole { delta, index } => {
                let mut bytes = Vec::with_capacity(expected.map_or(0, |e| e.size as usize));
                self.extract(*delta, *index, &mut bytes)
                    .with_context(|| format!("Failed to extract '{}'", path))?;
                if let Some(expected) = expected {
                    verify(path, expected, Sha256Hash::of(&bytes), bytes.len() as u64, "Extracted file")?;
                }
                Ok(bytes)
            }
            Source::Patch { delta, index, base } => {
                let expected = self
                    .chain
                    .expected_at(path, delta + 1)
                    .ok_or_else(|| anyhow!("'{}' has no manifest entry at an intermediate version", path))?;
                let dict = self.materialize(path, base, *delta)?;
                let temp_path = self.temp_dir.join(self.counters.temp_files.fetch_add(1, Ordering::Relaxed).to_string());
                let result = (|| -> Result<Vec<u8>> {
                    let mut temp = OutputFile::create(&temp_path)?;
                    self.apply_patch(*delta, *index, &dict, expected.size, &mut temp.writer)
                        .with_context(|| format!("Failed to patch '{}'", path))?;
                    drop(dict);
                    let (hash, len) = temp.finish()?;
                    verify(path, expected, hash, len, "Intermediate patched file")?;
                    Ok(fs::read(&temp_path)?)
                })();
                let _ = fs::remove_file(&temp_path);
                result
            }
        }
    }
}

/// The largest window a patch may use: enough to reach back over its whole base and output, never below the default.
pub fn patch_window_log_max(base_size: u64, output_size: u64) -> u32 {
    const DEFAULT_LIMIT: u32 = 27;
    let limit = if cfg!(target_pointer_width = "64") {
        31
    } else {
        30
    };
    let needed = highbit(base_size.max(output_size)) + 1;
    needed.clamp(DEFAULT_LIMIT, limit)
}

/// Index of the highest set bit, 0 for 0 and 1.
fn highbit(v: u64) -> u32 {
    63u32.saturating_sub(v.max(1).leading_zeros())
}
