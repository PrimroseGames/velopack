#nullable enable
using System.Runtime.ExceptionServices;
using Microsoft.Extensions.Logging;
using Velopack.Core;
using Velopack.Util;
using CentralEntry = Velopack.Packaging.Compression.ZstdZipReader.CentralEntry;

namespace Velopack.Packaging.Compression;

/// <summary>
/// Builds a delta package from two full packages by comparing their manifests. Only the files that changed are read: each one
/// is either copied whole, still compressed, from the new package, or replaced by a zstd patch from the base version's file.
/// </summary>
public class DeltaPackageBuilder
{
    private const string AppPrefix = "lib/app/";
    private const string PatchPrefix = "patch/";

    private readonly ILogger _logger;

    public DeltaPackageBuilder(ILogger logger)
    {
        _logger = logger;
    }

    public class DeltaStats
    {
        /// <summary>Files the base package does not have.</summary>
        public int New { get; set; }

        /// <summary>Files identical in both packages.</summary>
        public int Same { get; set; }

        /// <summary>Files in both packages whose contents differ (<see cref="ChangedPatched"/> plus <see cref="ChangedWhole"/>).</summary>
        public int Changed { get; set; }

        /// <summary>Changed files carried as a patch from the base version's file.</summary>
        public int ChangedPatched { get; set; }

        /// <summary>Changed files carried whole, because no patch was smaller.</summary>
        public int ChangedWhole { get; set; }

        /// <summary>Files in both packages (<see cref="Same"/> plus <see cref="Changed"/>).</summary>
        public int Processed { get; set; }

        /// <summary>Files the new package no longer has.</summary>
        public int Removed { get; set; }
    }

    public (ReleasePackage package, DeltaStats stats) CreateDeltaPackage(ReleasePackage basePackage, ReleasePackage newPackage, string outputFile,
        DeltaMode mode, Action<int> progress)
    {
        if (basePackage == null) throw new ArgumentNullException(nameof(basePackage));
        if (newPackage == null) throw new ArgumentNullException(nameof(newPackage));
        if (mode == DeltaMode.None) throw new ArgumentException("DeltaMode.None does not build a delta.", nameof(mode));
        if (String.IsNullOrEmpty(outputFile) || File.Exists(outputFile))
            throw new ArgumentException("The output file is null or already exists", nameof(outputFile));
        if (basePackage.PackageFile == null) throw new ArgumentException("The base package's release file is null", nameof(basePackage));
        if (!File.Exists(basePackage.PackageFile)) throw new FileNotFoundException("The base package release does not exist", basePackage.PackageFile);
        if (!File.Exists(newPackage.PackageFile)) throw new FileNotFoundException("The new package release does not exist", newPackage.PackageFile);

        if (basePackage.Version >= newPackage.Version) {
            throw new InvalidOperationException(
                $"Cannot create a delta package based on version {basePackage.Version} as it is a later or equal to the base version {newPackage.Version}");
        }

        progress(0);
        var baseFile = basePackage.PackageFile;
        var newFile = newPackage.PackageFile;
        var veloLogger = _logger.ToVelopackLogger();

        var newCentral = ZstdZipReader.ReadCentralDirectory(newFile);
        FileManifest newManifest;
        using (var zip = new FileStream(newFile, FileMode.Open, FileAccess.Read, FileShare.Read, 1)) {
            newManifest = FileManifest.ReadFromPackage(zip, newCentral)
                          ?? throw new UserInfoException(
                              $"'{Path.GetFileName(newFile)}' has no {FileManifest.FileName}, so it was not packed by this version of vpk. "
                              + "Pack it again to build a delta to it.");
        }

        var newApp = MatchManifestToEntries(newManifest, newCentral, newFile);

        var baseCentral = ZstdZipReader.ReadCentralDirectory(baseFile);
        FileManifest? baseManifest;
        using (var zip = new FileStream(baseFile, FileMode.Open, FileAccess.Read, FileShare.Read, 1)) {
            baseManifest = FileManifest.ReadFromPackage(zip, baseCentral);
        }

        if (baseManifest == null) {
            _logger.Info($"'{Path.GetFileName(baseFile)}' has no {FileManifest.FileName}; deriving one by hashing its files.");
            baseManifest = FileManifest.DeriveFromPackage(baseFile);
        }

        var baseApp = MatchManifestToEntries(baseManifest, baseCentral, baseFile);
        progress(5);

        var stats = new DeltaStats();
        var changed = new List<ChangedFile>();
        foreach (var e in newManifest.Entries) {
            if (!baseManifest.TryGet(e.Path, out var b)) {
                stats.New++;
                changed.Add(new ChangedFile(e, null, newApp[e.Path]));
            } else if (b.Sha256 == e.Sha256 && b.Size == e.Size) {
                stats.Same++;
            } else {
                stats.Changed++;
                changed.Add(new ChangedFile(e, baseApp[b.Path], newApp[e.Path]));
            }
        }

        stats.Processed = stats.Same + stats.Changed;
        stats.Removed = baseManifest.Entries.Count(b => !newManifest.TryGet(b.Path, out _));

        _logger.Info(
            $"Creating delta for {basePackage.Version} -> {newPackage.Version}: {newManifest.Entries.Count} files, "
            + $"{stats.Changed} changed, {stats.New} new, {stats.Same} unchanged, {stats.Removed} removed.");

        using var tempDirLifetime = TempUtil.GetTempDirectory(out var tempDir);
        CreatePatches(changed, baseFile, newFile, tempDir, mode, x => progress(CoreUtil.CalculateProgress(x, 5, 90)));

        var entries = new List<ZstdZipEntry>();
        foreach (var ce in newCentral) {
            if (!ce.Name.StartsWith(AppPrefix, StringComparison.Ordinal)) entries.Add(ZstdZipEntry.Raw(newFile, ce));
        }

        entries.Add(ZstdZipEntry.FromText(ZstdZip.DeltaEntryName, $"pkgdelta 1\nbase\t{baseManifest.Sha256}\n"));

        long patchBytes = 0, wholeBytes = 0;
        foreach (var c in changed) {
            if (c.PatchFile != null) {
                entries.Add(ZstdZipEntry.StoredFile(PatchPrefix + c.Manifest.Path, c.PatchFile));
                patchBytes += c.PatchLength;
                stats.ChangedPatched++;
                _logger.Debug($"{c.Manifest.Path}: patch of {c.PatchLength} bytes (whole entry is {c.New.CompressedSize}).");
            } else {
                entries.Add(ZstdZipEntry.Raw(newFile, c.New));
                wholeBytes += c.New.CompressedSize;
                if (c.Base != null) stats.ChangedWhole++;
                _logger.Debug($"{c.Manifest.Path}: whole, {c.New.CompressedSize} bytes{(c.Base == null ? " (new)" : "")}.");
            }
        }

        ZstdZip.SortEntries(entries);
        entries.Add(ZstdZipEntry.Raw(newFile, newCentral.Last(e => e.Name == FileManifest.EntryName)));

        ZstdZip.Write(outputFile, entries, new ZstdZipWriterOptions(), CoreUtil.CreateProgressDelegate(progress, 90, 100), veloLogger);
        progress(100);

        _logger.Info(
            $"Delta {basePackage.Version} -> {newPackage.Version}: {stats.ChangedPatched} patched ({patchBytes:N0} bytes), "
            + $"{stats.ChangedWhole} changed and {stats.New} new carried whole ({wholeBytes:N0} bytes), "
            + $"{stats.Same} unchanged, {stats.Removed} removed.");

        return (new ReleasePackage(outputFile), stats);
    }

    private void CreatePatches(List<ChangedFile> changed, string baseFile, string newFile, string tempDir, DeltaMode mode, Action<int> progress)
    {
        var candidates = changed.Where(c => c.Base is { } b && IsPatchable(c.Manifest.Path, b, c.New)).ToArray();
        if (candidates.Length == 0) {
            progress(100);
            return;
        }

        var zstd = new Zstd(HelperFile.GetZstdPath());
        int numParallel = Math.Clamp(Environment.ProcessorCount - 1, 1, 8);
        long totalBytes = Math.Max(1, candidates.Sum(c => c.Manifest.Size));
        long doneBytes = 0;
        _logger.Debug($"Creating {candidates.Length} zstd patches with {numParallel} parallel threads.");

        try {
            Parallel.For(
                0,
                candidates.Length,
                new ParallelOptions { MaxDegreeOfParallelism = numParallel },
                () => (Base: new FileStream(baseFile, FileMode.Open, FileAccess.Read, FileShare.Read, 1 << 16),
                    New: new FileStream(newFile, FileMode.Open, FileAccess.Read, FileShare.Read, 1 << 16)),
                (i, _, zips) => {
                    var c = candidates[i];
                    try {
                        CreatePatch(c, zips.Base, zips.New, Path.Combine(tempDir, i.ToString()), zstd, mode);
                    } catch (Exception ex) {
                        _logger.Error($"Failed to create zstd patch for '{c.Manifest.Path}'. " + Environment.NewLine + ex.Message);
                        throw;
                    }

                    var done = Interlocked.Add(ref doneBytes, c.Manifest.Size);
                    progress((int) (done * 100 / totalBytes));
                    return zips;
                },
                zips => {
                    zips.Base.Dispose();
                    zips.New.Dispose();
                });
        } catch (AggregateException ae) {
            var first = ae.Flatten().InnerExceptions[0];
            if (first is UserInfoException) ExceptionDispatchInfo.Capture(first).Throw();
            throw new UserInfoException(
                "Delta creation failed for one or more files. See log for details. To skip delta generation, use the '--delta none' argument.");
        }

        progress(100);
    }

    private static void CreatePatch(ChangedFile c, FileStream baseZip, FileStream newZip, string tempPrefix, Zstd zstd, DeltaMode mode)
    {
        var oldPath = tempPrefix + ".old";
        var newPath = tempPrefix + ".new";
        var patchPath = tempPrefix + ".patch";
        try {
            using (var fs = new FileStream(oldPath, FileMode.CreateNew, FileAccess.Write, FileShare.None, 0)) {
                ZstdZipReader.DecodeEntry(baseZip, c.Base!.Value, fs);
            }

            using (var fs = new FileStream(newPath, FileMode.CreateNew, FileAccess.Write, FileShare.None, 0)) {
                ZstdZipReader.DecodeEntry(newZip, c.New, fs);
            }

            zstd.CreatePatch(oldPath, newPath, patchPath, mode);
        } finally {
            File.Delete(oldPath);
            File.Delete(newPath);
        }

        var length = new FileInfo(patchPath).Length;
        if (length < c.New.CompressedSize) {
            c.PatchFile = patchPath;
            c.PatchLength = length;
        } else {
            File.Delete(patchPath);
        }
    }

    private static bool IsPatchable(string path, CentralEntry baseEntry, CentralEntry newEntry) =>
        path != CoreUtil.UpdaterFileName
        && !path.EndsWith("_ExecutionStub.exe", StringComparison.Ordinal)
        && path != CoreUtil.SpecVersionFileName
        && baseEntry.UncompressedSize > 0
        && newEntry.UncompressedSize > 0
        && Zstd.CanPatchFrom(baseEntry.UncompressedSize);

    /// <summary>Maps each manifest path to its zip entry, checking the manifest and the package's lib/app/ files agree.</summary>
    private static Dictionary<string, CentralEntry> MatchManifestToEntries(FileManifest manifest, List<CentralEntry> central, string packageFile)
    {
        var files = new Dictionary<string, CentralEntry>(StringComparer.Ordinal);
        foreach (var e in central) {
            if (!e.Name.StartsWith(AppPrefix, StringComparison.Ordinal) || e.Name.EndsWith('/') || e.Name == FileManifest.EntryName) continue;
            if (!files.TryAdd(e.Name.Substring(AppPrefix.Length), e)) {
                throw new InvalidDataException($"'{packageFile}' holds '{e.Name}' twice.");
            }
        }

        foreach (var m in manifest.Entries) {
            if (!files.TryGetValue(m.Path, out var e)) {
                throw new InvalidDataException($"The manifest of '{packageFile}' lists '{m.Path}', which the package does not hold.");
            }

            if (e.UncompressedSize != m.Size) {
                throw new InvalidDataException($"The manifest of '{packageFile}' gives '{m.Path}' {m.Size} bytes, the package holds {e.UncompressedSize}.");
            }
        }

        if (files.Count != manifest.Entries.Count) {
            var extra = files.Keys.First(k => !manifest.TryGet(k, out _));
            throw new InvalidDataException($"'{packageFile}' holds '{AppPrefix}{extra}', which its manifest does not list.");
        }

        return files;
    }

    private sealed class ChangedFile(FileManifestEntry manifest, CentralEntry? baseEntry, CentralEntry newEntry)
    {
        public FileManifestEntry Manifest { get; } = manifest;
        public CentralEntry? Base { get; } = baseEntry;
        public CentralEntry New { get; } = newEntry;
        public string? PatchFile { get; set; }
        public long PatchLength { get; set; }
    }
}
