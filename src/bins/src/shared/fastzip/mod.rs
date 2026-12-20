#![allow(dead_code)]

mod cloneable_seekable_reader;
mod positioned_file;
mod progress_updater;
mod ripunzip;

pub use positioned_file::PositionedFile;

use anyhow::{anyhow, Context, Result};
use rayon::prelude::*;
use ripunzip::{UnzipEngine, UnzipOptions};
use std::{
    fs::{self, File},
    io::{self, BufReader, BufWriter},
    path::{Path, PathBuf},
    sync::Mutex,
};
use walkdir::WalkDir;
use zip::{
    write::{PreparedZipFile, SimpleFileOptions},
    CompressionMethod, ZipArchive, ZipWriter, ZIP64_BYTES_THR,
};

/// zstd level for package payload entries.
const PAYLOAD_ZSTD_LEVEL: i64 = 3;

/// Entries up to this size are compressed in memory; larger ones are compressed into a temporary file.
const IN_MEMORY_ENTRY_LIMIT: u64 = 16 * 1024 * 1024;

/// Whether a package entry is Deflate rather than zstd: everything outside `lib/` except a delta's patches, plus
/// the updater, version manifest, file manifest and delta header, which the C# client library reads with a zip
/// reader that has no zstd.
pub fn is_deflate_entry(name: &str) -> bool {
    if is_patch_entry(name) {
        return false;
    }
    !name.starts_with("lib/")
        || name == "lib/app/Squirrel.exe"
        || name == "lib/app/sq.version"
        || name == "lib/app/sq.manifest"
        || name == "lib/app/sq.delta"
}

/// Whether a package entry is a delta's zstd patch, which is Stored since it is already compressed.
pub fn is_patch_entry(name: &str) -> bool {
    name.starts_with("patch/")
}

/// Whether zstd shrank an entry enough to keep it compressed: under 98% of its size.
pub fn is_worth_compressing(compressed_size: u64, size: u64) -> bool {
    (compressed_size as u128) * 100 < (size as u128) * 98
}

/// A trait of types which wish to hear progress updates on the unzip.
pub trait UnzipProgressReporter: Sync {
    /// Extraction has begun on a file.
    fn extraction_starting(&self, _display_name: &str) {}
    /// Extraction has finished on a file.
    fn extraction_finished(&self, _display_name: &str) {}
    /// The total number of compressed bytes we expect to extract.
    fn total_bytes_expected(&self, _expected: u64) {}
    /// Some bytes of a file have been decompressed.
    fn bytes_extracted(&self, _count: u64) {}
}

/// A progress reporter which does nothing.
struct NullProgressReporter;

impl UnzipProgressReporter for NullProgressReporter {}

pub fn extract_to_directory<'b, P1: AsRef<Path>, P2: AsRef<Path>>(
    archive_file: P1,
    target_dir: P2,
    progress_reporter: Option<Box<dyn UnzipProgressReporter + Sync + 'b>>,
) -> Result<()> {
    let target_dir = target_dir.as_ref().to_path_buf();
    let file = File::open(archive_file)?;
    let engine = UnzipEngine::for_file(file)?;
    let null_progress = Box::new(NullProgressReporter {});
    let options = UnzipOptions {
        filename_filter: None,
        progress_reporter: progress_reporter.unwrap_or(null_progress),
        output_directory: Some(target_dir),
        password: None,
        single_threaded: false,
    };
    engine.unzip(options)?;
    Ok(())
}

/// Zips every file under `target_dir` into a package at `output_file`, compressing entries in parallel.
/// Metadata entries (see [`is_deflate_entry`]) are Deflate and patches Stored; the rest are zstd, or Stored when
/// empty or when zstd does not get them under 98% of their size. Entry order follows completion, not the directory.
pub fn compress_directory<P1: AsRef<Path>, P2: AsRef<Path>>(target_dir: P1, output_file: P2) -> Result<()> {
    let target_dir = target_dir.as_ref();
    let output_file = output_file.as_ref();
    let file_name = output_file
        .file_name()
        .ok_or_else(|| anyhow!("Output path has no file name: {:?}", output_file))?;
    let mut spill_name = file_name.to_os_string();
    spill_name.push(".parts");
    let spill_dir = output_file.with_file_name(spill_name);
    if spill_dir.exists() {
        fs::remove_dir_all(&spill_dir)?;
    }
    fs::create_dir_all(&spill_dir)?;

    let result = compress_directory_into(target_dir, output_file, &spill_dir);
    let _ = fs::remove_dir_all(&spill_dir);
    result
}

fn compress_directory_into(target_dir: &Path, output_file: &Path, spill_dir: &Path) -> Result<()> {
    let writer = Mutex::new(ZipWriter::new(BufWriter::with_capacity(1024 * 1024, File::create(output_file)?)));
    let relative_paths = enumerate_files_relative(target_dir);

    relative_paths.par_iter().enumerate().try_for_each(|(i, relative_path)| -> Result<()> {
        let full_path = target_dir.join(relative_path);
        let name = relative_path.to_string_lossy().replace('\\', "/");
        let spill_path = spill_dir.join(format!("{i}.zip"));
        add_entry(&writer, &name, &full_path, &spill_path).with_context(|| format!("Failed to add '{name}' to package"))
    })?;

    let writer = writer.into_inner().map_err(|_| anyhow!("Package writer lock was poisoned"))?;
    writer.finish()?.into_inner().map_err(|e| e.into_error())?.sync_all()?;
    Ok(())
}

fn entry_options(method: CompressionMethod, level: Option<i64>, large_file: bool) -> SimpleFileOptions {
    SimpleFileOptions::default()
        .compression_method(method)
        .compression_level(level)
        .large_file(large_file)
}

fn add_entry(writer: &Mutex<ZipWriter<BufWriter<File>>>, name: &str, full_path: &Path, spill_path: &Path) -> Result<()> {
    let size = fs::metadata(full_path)?.len();
    let deflate = is_deflate_entry(name);
    if (size == 0 && !deflate) || is_patch_entry(name) {
        return add_stored(writer, name, full_path, size);
    }

    let (method, level) = if deflate {
        (CompressionMethod::Deflated, None)
    } else {
        (CompressionMethod::Zstd, Some(PAYLOAD_ZSTD_LEVEL))
    };
    // an incompressible entry just under the zip64 limit can grow past it by its block headers
    let large_file = size.saturating_add(size >> 12).saturating_add(4096) >= ZIP64_BYTES_THR;
    let options = entry_options(method, level, large_file);

    if size <= IN_MEMORY_ENTRY_LIMIT {
        let prepared = PreparedZipFile::from_path(name, full_path, options)?;
        if !deflate && !is_worth_compressing(prepared.compressed_size(), prepared.uncompressed_size()) {
            return add_stored(writer, name, full_path, size);
        }
        lock(writer)?.add_prepared_file(prepared)?;
        return Ok(());
    }

    let result = add_spilled(writer, name, full_path, spill_path, options, !deflate, size);
    let _ = fs::remove_file(spill_path);
    result
}

/// Compresses one entry into a single-entry zip at `spill_path`, then copies its compressed bytes into the
/// package, or writes the file Stored when `store_if_not_shrunk` and zstd did not shrink it enough.
fn add_spilled(
    writer: &Mutex<ZipWriter<BufWriter<File>>>,
    name: &str,
    full_path: &Path,
    spill_path: &Path,
    options: SimpleFileOptions,
    store_if_not_shrunk: bool,
    size: u64,
) -> Result<()> {
    let mut spill = ZipWriter::new(BufWriter::with_capacity(1024 * 1024, File::create(spill_path)?));
    spill.start_file(name, options)?;
    io::copy(&mut BufReader::with_capacity(1024 * 1024, File::open(full_path)?), &mut spill)?;
    spill.finish()?.into_inner().map_err(|e| e.into_error())?;

    let mut spilled = ZipArchive::new(BufReader::with_capacity(1024 * 1024, File::open(spill_path)?))?;
    let entry = spilled.by_index_data(0)?;
    if entry.size() != size {
        return Err(anyhow!("File changed while it was being compressed"));
    }
    if store_if_not_shrunk && !is_worth_compressing(entry.compressed_size(), entry.size()) {
        drop(spilled);
        return add_stored(writer, name, full_path, size);
    }

    let raw = spilled.by_index_raw(0)?;
    lock(writer)?.raw_copy_file(raw)?;
    Ok(())
}

/// Streams a file into the package uncompressed.
fn add_stored(writer: &Mutex<ZipWriter<BufWriter<File>>>, name: &str, full_path: &Path, size: u64) -> Result<()> {
    let options = entry_options(CompressionMethod::Stored, None, size >= ZIP64_BYTES_THR);
    let mut source = BufReader::with_capacity(1024 * 1024, File::open(full_path)?);
    let mut writer = lock(writer)?;
    writer.start_file(name, options)?;
    io::copy(&mut source, &mut *writer)?;
    Ok(())
}

fn lock<T>(mutex: &Mutex<T>) -> Result<std::sync::MutexGuard<'_, T>> {
    mutex.lock().map_err(|_| anyhow!("Package writer lock was poisoned"))
}

pub fn enumerate_files_relative<P: AsRef<Path>>(dir: P) -> Vec<PathBuf> {
    WalkDir::new(&dir)
        .follow_links(false)
        .into_iter()
        .filter_map(|entry| entry.ok())
        .filter(|entry| entry.file_type().is_file())
        .map(|entry| entry.path().strip_prefix(&dir).map(|p| p.to_path_buf()))
        .filter_map(|entry| entry.ok())
        .collect()
}
