using System.IO.Compression;
using System.Security.Cryptography;
using System.Text;
using Velopack.Packaging.Compression;
using Velopack.Core;
using Velopack.Util;
using CentralEntry = Velopack.Packaging.Compression.ZstdZipReader.CentralEntry;

namespace Velopack.Packaging.Tests;

public class DeltaPackageBuilderTests(ITestOutputHelper output)
{
    private const string Id = "DeltaApp";

    private static byte[] RandomBytes(int length, int seed)
    {
        var b = new byte[length];
        new Random(seed).NextBytes(b);
        return b;
    }

    private static byte[] WithChangedRegion(byte[] source, int offset, int length, int seed)
    {
        var b = source.ToArray();
        new Random(seed).NextBytes(b.AsSpan(offset, length));
        return b;
    }

    private static string Nuspec(string version) => $"""
        <?xml version="1.0" encoding="utf-8"?>
        <package xmlns="http://schemas.microsoft.com/packaging/2010/07/nuspec.xsd">
        <metadata>
        <id>{Id}</id>
        <title>{Id}</title>
        <description>{Id}</description>
        <authors>Test</authors>
        <version>{version}</version>
        </metadata>
        </package>
        """;

    private static void WriteTree(string root, Dictionary<string, byte[]> files)
    {
        foreach (var (path, data) in files) {
            var full = Path.Combine(root, path.Replace('/', Path.DirectorySeparatorChar));
            Directory.CreateDirectory(Path.GetDirectoryName(full)!);
            File.WriteAllBytes(full, data);
        }
    }

    /// <summary>Writes a full package the way vpk pack does: the nuspec and package parts, then the app tree under lib/app/.</summary>
    private static string WriteFullPackage(string dir, string version, Dictionary<string, byte[]> files, bool withManifest = true)
    {
        var app = Path.Combine(dir, "app-" + version);
        files = new Dictionary<string, byte[]>(files) { ["pkg.version"] = Encoding.UTF8.GetBytes(Nuspec(version)) };
        WriteTree(app, files);

        var entries = new List<ZstdZipEntry> {
            ZstdZipEntry.FromText(Id + ".nuspec", Nuspec(version)),
            ZstdZipEntry.FromText("[Content_Types].xml", "<Types />"),
            ZstdZipEntry.FromText("_rels/.rels", "<Relationships />"),
        };
        entries.AddRange(ZstdZip.EnumerateDirectory(app, "lib/app/", followSymlinks: true));
        ZstdZip.SortEntries(entries);

        var pkg = Path.Combine(dir, $"{Id}-{version}-full.nupkg");
        if (withManifest) ZstdZip.WritePackage(pkg, entries);
        else ZstdZip.Write(pkg, entries);
        return pkg;
    }

    private static (Dictionary<string, byte[]> Base, Dictionary<string, byte[]> New) CreatePair()
    {
        var big = RandomBytes(2 << 20, 1);
        var nested = RandomBytes(600_000, 2);
        var updater = RandomBytes(400_000, 3);
        var unchanged = RandomBytes(200_000, 4);

        var baseFiles = new Dictionary<string, byte[]> {
            ["Update.exe"] = updater,
            ["unchanged.bin"] = unchanged,
            ["empty.bin"] = [],
            ["removed.txt"] = Encoding.UTF8.GetBytes("only in the base"),
            ["small.txt"] = Encoding.UTF8.GetBytes("v1"),
            ["big.bin"] = big,
            ["nested/dir/changed.dat"] = nested,
        };

        var newFiles = new Dictionary<string, byte[]> {
            // a small edit a patch would win on, but Squirrel.exe is never patched
            ["Update.exe"] = WithChangedRegion(updater, 1000, 64, 10),
            ["unchanged.bin"] = unchanged,
            ["empty.bin"] = [],
            ["added.bin"] = RandomBytes(50_000, 11),
            ["small.txt"] = Encoding.UTF8.GetBytes("version two"),
            ["big.bin"] = WithChangedRegion(big, 500_000, 4096, 12),
            ["nested/dir/changed.dat"] = WithChangedRegion(nested, 100, 512, 13),
        };

        return (baseFiles, newFiles);
    }

    private static byte[] ReadCompressed(string zip, CentralEntry entry)
    {
        using var fs = File.OpenRead(zip);
        fs.Position = ZstdZipReader.GetDataOffset(fs, entry);
        var data = new byte[entry.CompressedSize];
        fs.ReadExactly(data);
        return data;
    }

    private static byte[] ReadDecoded(string zip, CentralEntry entry)
    {
        using var fs = File.OpenRead(zip);
        return ZstdZipReader.ReadEntryBytes(fs, entry);
    }

    private static string Sha256Hex(byte[] data) => Convert.ToHexString(SHA256.HashData(data)).ToLowerInvariant();

    [Fact]
    public void DeltaHoldsOnlyWhatChanged()
    {
        using var _ = TempUtil.GetTempDirectory(out var temp);
        using var logger = output.BuildLoggerFor<DeltaPackageBuilderTests>();
        var (baseFiles, newFiles) = CreatePair();
        var basePkg = WriteFullPackage(temp, "1.0.0", baseFiles);
        var newPkg = WriteFullPackage(temp, "2.0.0", newFiles);
        var deltaPkg = Path.Combine(temp, $"{Id}-2.0.0-delta.nupkg");

        var progress = new List<int>();
        var (package, stats) = new DeltaPackageBuilder(logger).CreateDeltaPackage(
            new ReleasePackage(basePkg), new ReleasePackage(newPkg), deltaPkg, DeltaMode.BestSpeed, p => { lock (progress) progress.Add(p); });

        Assert.Equal(deltaPkg, package.PackageFile);
        Assert.Equal(100, progress.Last());
        Assert.Equal(1, stats.New);
        Assert.Equal(2, stats.Same);
        Assert.Equal(5, stats.Changed);
        Assert.Equal(2, stats.ChangedPatched);
        Assert.Equal(3, stats.ChangedWhole);
        Assert.Equal(7, stats.Processed);
        Assert.Equal(1, stats.Removed);

        var delta = ZstdZipReader.ReadCentralDirectory(deltaPkg);
        var names = delta.Select(e => e.Name).ToArray();
        Assert.Equal(
            new[] {
                Id + ".nuspec",
                "[Content_Types].xml",
                "_rels/.rels",
                "lib/app/Update.exe",
                "lib/app/added.bin",
                "lib/app/small.txt",
                "lib/app/pkg.delta",
                "lib/app/pkg.version",
                "patch/big.bin",
                "patch/nested/dir/changed.dat",
                FileManifest.EntryName,
            }.Order(StringComparer.Ordinal),
            names.Order(StringComparer.Ordinal));

        // ordinal order, the manifest last
        Assert.Equal(FileManifest.EntryName, names[^1]);
        Assert.Equal(names[..^1].Order(StringComparer.Ordinal), names[..^1]);

        // whole entries and package parts are the new package's compressed bytes, unchanged
        var full = ZstdZipReader.ReadCentralDirectory(newPkg).ToDictionary(e => e.Name);
        foreach (var e in delta.Where(e => !e.Name.StartsWith("patch/") && e.Name != ZstdZip.DeltaEntryName)) {
            var f = full[e.Name];
            Assert.Equal(f.Method, e.Method);
            Assert.Equal(f.Crc, e.Crc);
            Assert.Equal(f.UncompressedSize, e.UncompressedSize);
            Assert.Equal(ReadCompressed(newPkg, f), ReadCompressed(deltaPkg, e));
        }

        var byName = delta.ToDictionary(e => e.Name);
        Assert.Equal(ZstdZip.MethodDeflate, byName["lib/app/pkg.version"].Method);
        Assert.Equal(ZstdZip.MethodDeflate, byName["lib/app/Update.exe"].Method);
        Assert.Equal(ZstdZip.MethodDeflate, byName[FileManifest.EntryName].Method);

        // the manifest is the new package's, byte for byte
        var newManifest = FileManifest.ReadFromPackage(newPkg)!;
        Assert.Equal(newManifest.Bytes, FileManifest.ReadFromPackage(deltaPkg)!.Bytes);

        // sq.delta names the base manifest
        var baseManifest = FileManifest.ReadFromPackage(basePkg)!;
        var deltaHeader = byName[ZstdZip.DeltaEntryName];
        Assert.Equal(ZstdZip.MethodDeflate, deltaHeader.Method);
        Assert.Equal(Encoding.UTF8.GetBytes($"pkgdelta 1\nbase\t{baseManifest.Sha256}\n"), ReadDecoded(deltaPkg, deltaHeader));
        Assert.Equal(Sha256Hex(baseManifest.Bytes), baseManifest.Sha256);

        // patches are stored, smaller than the whole entry, and rebuild the new file from the base one
        var zstd = new Zstd(HelperFile.GetZstdPath());
        foreach (var path in new[] { "big.bin", "nested/dir/changed.dat" }) {
            var patch = byName["patch/" + path];
            Assert.Equal(ZstdZip.MethodStored, patch.Method);
            Assert.True(patch.CompressedSize < full["lib/app/" + path].CompressedSize);

            var dir = Path.Combine(temp, "apply", path.Replace('/', '_'));
            Directory.CreateDirectory(dir);
            File.WriteAllBytes(Path.Combine(dir, "old"), baseFiles[path]);
            File.WriteAllBytes(Path.Combine(dir, "patch"), ReadDecoded(deltaPkg, patch));
            zstd.ApplyPatch(Path.Combine(dir, "old"), Path.Combine(dir, "patch"), Path.Combine(dir, "new"));
            Assert.Equal(newFiles[path], File.ReadAllBytes(Path.Combine(dir, "new")));
        }

        // the delta still reads as a package
        Assert.Equal("2.0.0", package.Version.ToString());
        using var archive = ZipFile.OpenRead(deltaPkg);
        Assert.Equal(names.Length, archive.Entries.Count);
    }

    [Fact]
    public void BaseWithoutManifestIsHashedInsteadOfExtracted()
    {
        using var _ = TempUtil.GetTempDirectory(out var temp);
        using var logger = output.BuildLoggerFor<DeltaPackageBuilderTests>();
        var (baseFiles, newFiles) = CreatePair();

        // a package published before manifests existed: no sq.manifest, every entry Deflate
        var withManifestDir = Directory.CreateDirectory(Path.Combine(temp, "with")).FullName;
        var withManifest = WriteFullPackage(withManifestDir, "1.0.0", baseFiles);
        var legacyTree = Path.Combine(temp, "legacy");
        WriteTree(Path.Combine(legacyTree, "lib", "app"), new Dictionary<string, byte[]>(baseFiles) { ["pkg.version"] = Encoding.UTF8.GetBytes(Nuspec("1.0.0")) });
        File.WriteAllText(Path.Combine(legacyTree, Id + ".nuspec"), Nuspec("1.0.0"));
        var basePkg = Path.Combine(temp, $"{Id}-1.0.0-full.nupkg");
        ZipFile.CreateFromDirectory(legacyTree, basePkg);
        Assert.Null(FileManifest.ReadFromPackage(basePkg));

        var newPkg = WriteFullPackage(temp, "2.0.0", newFiles);
        var deltaPkg = Path.Combine(temp, $"{Id}-2.0.0-delta.nupkg");
        var (_, stats) = new DeltaPackageBuilder(logger).CreateDeltaPackage(
            new ReleasePackage(basePkg), new ReleasePackage(newPkg), deltaPkg, DeltaMode.BestSpeed, _ => { });

        Assert.Contains(logger.Entries, e => e.Message?.Contains("deriving one by hashing its files") == true);
        Assert.Equal(2, stats.ChangedPatched);
        Assert.Equal(1, stats.Removed);

        // the derived manifest is the one the base would have carried
        var derived = FileManifest.DeriveFromPackage(basePkg);
        Assert.Equal(FileManifest.ReadFromPackage(withManifest)!.Bytes, derived.Bytes);

        var delta = ZstdZipReader.ReadCentralDirectory(deltaPkg).ToDictionary(e => e.Name);
        Assert.Equal(
            Encoding.UTF8.GetBytes($"pkgdelta 1\nbase\t{derived.Sha256}\n"),
            ReadDecoded(deltaPkg, delta[ZstdZip.DeltaEntryName]));
        Assert.Contains("patch/big.bin", delta.Keys);
    }

    [Fact]
    public void NewPackageWithoutManifestIsRefused()
    {
        using var _ = TempUtil.GetTempDirectory(out var temp);
        using var logger = output.BuildLoggerFor<DeltaPackageBuilderTests>();
        var (baseFiles, newFiles) = CreatePair();
        var basePkg = WriteFullPackage(temp, "1.0.0", baseFiles);
        var newPkg = WriteFullPackage(temp, "2.0.0", newFiles, withManifest: false);
        var deltaPkg = Path.Combine(temp, "delta.nupkg");

        Assert.Throws<UserInfoException>(() => new DeltaPackageBuilder(logger).CreateDeltaPackage(
            new ReleasePackage(basePkg), new ReleasePackage(newPkg), deltaPkg, DeltaMode.BestSpeed, _ => { }));
        Assert.False(File.Exists(deltaPkg));
    }

    [Fact]
    public void IdenticalContentsGiveAnEmptyDelta()
    {
        using var _ = TempUtil.GetTempDirectory(out var temp);
        using var logger = output.BuildLoggerFor<DeltaPackageBuilderTests>();
        var (baseFiles, _) = CreatePair();
        var basePkg = WriteFullPackage(temp, "1.0.0", baseFiles);
        var newPkg = WriteFullPackage(temp, "1.0.1", baseFiles);
        var deltaPkg = Path.Combine(temp, "delta.nupkg");

        var (_, stats) = new DeltaPackageBuilder(logger).CreateDeltaPackage(
            new ReleasePackage(basePkg), new ReleasePackage(newPkg), deltaPkg, DeltaMode.BestSize, _ => { });

        // only sq.version differs between the two
        Assert.Equal(1, stats.Changed);
        Assert.Equal(0, stats.New);
        Assert.Equal(0, stats.Removed);
        var names = ZstdZipReader.ReadCentralDirectory(deltaPkg).Select(e => e.Name).Where(n => n.StartsWith("lib/") || n.StartsWith("patch/"));
        Assert.Equal(new[] { "lib/app/pkg.delta", "lib/app/pkg.version", FileManifest.EntryName }, names);
    }
}
