using System.IO.Compression;
using System.Security.Cryptography;
using System.Text;
using Velopack.NuGet;
using Velopack.Packaging.Compression;
using Velopack.Util;

namespace Velopack.Packaging.Tests;

public class ZstdZipTests
{
    private const string Nuspec = """
        <?xml version="1.0" encoding="utf-8"?>
        <package xmlns="http://schemas.microsoft.com/packaging/2010/07/nuspec.xsd">
        <metadata>
        <id>ZstdZipApp</id>
        <title>Zstd Zip App</title>
        <description>Zstd Zip App</description>
        <authors>Test</authors>
        <version>1.2.3</version>
        </metadata>
        </package>
        """;

    private static string CreateSampleTree(string root)
    {
        var src = Path.Combine(root, "src");
        var app = Path.Combine(src, "lib", "app");
        Directory.CreateDirectory(Path.Combine(app, "nested", "deeper"));
        Directory.CreateDirectory(Path.Combine(app, "empty_dir"));
        Directory.CreateDirectory(Path.Combine(app, "only_empty", "child"));

        File.WriteAllText(Path.Combine(src, "ZstdZipApp.nuspec"), Nuspec);
        File.WriteAllText(Path.Combine(src, "[Content_Types].xml"), "<Types />");
        Directory.CreateDirectory(Path.Combine(src, "_rels"));
        File.WriteAllText(Path.Combine(src, "_rels", ".rels"), "<Relationships />");

        File.WriteAllBytes(Path.Combine(app, "empty.bin"), []);
        File.WriteAllText(Path.Combine(app, "tiny.txt"), "hi");
        File.WriteAllText(Path.Combine(app, "pkg.version"), Nuspec);
        File.WriteAllBytes(Path.Combine(app, "Update.exe"), CompressibleBytes(300_000, 7));
        File.WriteAllBytes(Path.Combine(app, "random.bin"), RandomBytes(3 * 1024 * 1024, 1));
        File.WriteAllBytes(Path.Combine(app, "nested", "compressible.bin"), CompressibleBytes(6 * 1024 * 1024, 2));
        File.WriteAllBytes(Path.Combine(app, "nested", "deeper", "large_compressible.bin"), CompressibleBytes(5 * 1024 * 1024, 3));
        File.WriteAllBytes(Path.Combine(app, "nested", "deeper", "large_random.bin"), RandomBytes(5 * 1024 * 1024, 4));
        File.WriteAllText(Path.Combine(app, "nested", "ユーザー_🚀_テスト.txt"), String.Concat(Enumerable.Repeat("unicode name ", 100)));
        File.WriteAllText(Path.Combine(app, "Ünïcödé dir name ✓.json"), "{\"a\": 1}");
        return src;
    }

    private static byte[] RandomBytes(int length, int seed)
    {
        var b = new byte[length];
        new Random(seed).NextBytes(b);
        return b;
    }

    private static byte[] CompressibleBytes(int length, int seed)
    {
        var rnd = new Random(seed);
        var words = Enumerable.Range(0, 64).Select(i => Encoding.ASCII.GetBytes($"word{i}_{rnd.Next()} ")).ToArray();
        var b = new byte[length];
        int p = 0;
        while (p < length) {
            var w = words[rnd.Next(words.Length)];
            var n = Math.Min(w.Length, length - p);
            Array.Copy(w, 0, b, p, n);
            p += n;
        }

        return b;
    }

    // forces the multi-threaded temp-file path for the 5 MB files
    private static ZstdZipWriterOptions SmallThresholds(int parallelism = 8) => new() {
        MaxParallelism = parallelism,
        LargeEntryThreshold = 4L << 20,
    };

    private static void AssertTreesEqual(string expected, string actual)
    {
        var e = Directory.EnumerateFileSystemEntries(expected, "*", SearchOption.AllDirectories)
            .Select(p => Path.GetRelativePath(expected, p)).OrderBy(p => p, StringComparer.Ordinal).ToArray();
        var a = Directory.EnumerateFileSystemEntries(actual, "*", SearchOption.AllDirectories)
            .Select(p => Path.GetRelativePath(actual, p)).OrderBy(p => p, StringComparer.Ordinal).ToArray();
        Assert.Equal(e, a);
        foreach (var rel in e) {
            var ep = Path.Combine(expected, rel);
            if (File.Exists(ep)) {
                Assert.True(File.ReadAllBytes(ep).AsSpan().SequenceEqual(File.ReadAllBytes(Path.Combine(actual, rel))), rel);
            }
        }
    }

    private static Dictionary<string, ZstdZipReader.CentralEntry> ReadEntries(string zip) =>
        ZstdZipReader.ReadCentralDirectory(zip).ToDictionary(e => e.Name);

    [Fact]
    public void RoundTripPreservesTreeAndPicksMethods()
    {
        using var _ = TempUtil.GetTempDirectory(out var temp);
        var src = CreateSampleTree(temp);
        var zip = Path.Combine(temp, "out.nupkg");
        var progress = new List<int>();

        ZstdZip.CreateFromDirectory(zip, src, SmallThresholds(), progress.Add);

        Assert.Equal(100, progress.Last());
        var entries = ReadEntries(zip);
        Assert.Equal(ZstdZip.MethodDeflate, entries["ZstdZipApp.nuspec"].Method);
        Assert.Equal(ZstdZip.MethodDeflate, entries["[Content_Types].xml"].Method);
        Assert.Equal(ZstdZip.MethodDeflate, entries["_rels/.rels"].Method);
        Assert.Equal(ZstdZip.MethodDeflate, entries["lib/app/Update.exe"].Method);
        Assert.Equal(ZstdZip.MethodDeflate, entries["lib/app/pkg.version"].Method);
        Assert.Equal(ZstdZip.MethodStored, entries["lib/app/empty.bin"].Method);
        Assert.Equal(ZstdZip.MethodStored, entries["lib/app/random.bin"].Method);
        Assert.Equal(ZstdZip.MethodStored, entries["lib/app/nested/deeper/large_random.bin"].Method);
        Assert.Equal(ZstdZip.MethodZstd, entries["lib/app/nested/compressible.bin"].Method);
        Assert.Equal(ZstdZip.MethodZstd, entries["lib/app/nested/deeper/large_compressible.bin"].Method);
        Assert.Equal(ZstdZip.MethodZstd, entries["lib/app/nested/ユーザー_🚀_テスト.txt"].Method);
        Assert.Equal(ZstdZip.MethodStored, entries["lib/app/empty_dir/"].Method);
        Assert.Equal(ZstdZip.MethodStored, entries["lib/app/only_empty/child/"].Method);
        Assert.DoesNotContain("lib/app/only_empty/", entries.Keys);
        Assert.True(entries["lib/app/nested/compressible.bin"].CompressedSize < 6 * 1024 * 1024 / 4);

        // names are sorted ordinally
        var names = ZstdZipReader.ReadCentralDirectory(zip).Select(e => e.Name).ToArray();
        Assert.Equal(names.OrderBy(n => n, StringComparer.Ordinal), names);

        var outDir = Path.Combine(temp, "extracted");
        Directory.CreateDirectory(outDir);
        File.WriteAllText(Path.Combine(outDir, "stale.txt"), "removed by extraction");
        var extractProgress = new List<int>();
        ZstdZip.ExtractToDirectory(null, zip, outDir, progress: extractProgress.Add, maxParallelism: 4);
        Assert.Equal(100, extractProgress.Last());
        AssertTreesEqual(src, outDir);
    }

    [Fact]
    public void ZstdEntriesDecodeWithDefaultDecoder()
    {
        using var _ = TempUtil.GetTempDirectory(out var temp);
        var src = CreateSampleTree(temp);
        var zip = Path.Combine(temp, "out.nupkg");
        ZstdZip.CreateFromDirectory(zip, src, SmallThresholds());

        using var fs = File.OpenRead(zip);
        foreach (var e in ReadEntries(zip).Values.Where(e => e.Method == ZstdZip.MethodZstd)) {
            var header = new byte[30];
            fs.Position = e.LocalHeaderOffset;
            fs.ReadExactly(header);
            fs.Position = e.LocalHeaderOffset + 30 + BitConverter.ToUInt16(header, 26) + BitConverter.ToUInt16(header, 28);
            Assert.Equal(63, BitConverter.ToUInt16(header, 4));
            Assert.Equal(0x0800, BitConverter.ToUInt16(header, 6) & 0x0808);
            Assert.Equal((uint) e.CompressedSize, BitConverter.ToUInt32(header, 18));
            Assert.Equal((uint) e.UncompressedSize, BitConverter.ToUInt32(header, 22));
            var data = new byte[e.CompressedSize];
            fs.ReadExactly(data);

            // magic, then a frame header whose window fits a default decoder
            Assert.Equal(0xFD2FB528u, BitConverter.ToUInt32(data, 0));
            using var d = new ZstdSharp.Decompressor();
            Assert.Equal((ulong) e.UncompressedSize, ZstdSharp.Decompressor.GetDecompressedSize(data));
            var decoded = d.Unwrap(data, (int) e.UncompressedSize);
            Assert.Equal(e.UncompressedSize, decoded.Length);
        }
    }

    [Fact]
    public void DeflateEntriesOpenWithSystemIoCompression()
    {
        using var _ = TempUtil.GetTempDirectory(out var temp);
        var updater = CompressibleBytes(200_000, 9);
        var payload = CompressibleBytes(2_000_000, 10);
        var zip = Path.Combine(temp, "mixed.nupkg");
        var entries = new List<ZstdZipEntry> {
            ZstdZipEntry.FromText("ZstdZipApp.nuspec", Nuspec),
            ZstdZipEntry.FromText("[Content_Types].xml", "<Types />"),
            ZstdZipEntry.FromText("_rels/.rels", "<Relationships />"),
            // sorts ahead of the updater and shares its suffix; it must not be taken for the updater
            ZstdZipEntry.FromBytes("lib/app/AutoUpdate.exe", CompressibleBytes(50_000, 11)),
            ZstdZipEntry.FromBytes("lib/app/Update.exe", updater),
            ZstdZipEntry.FromText("lib/app/pkg.version", Nuspec),
            ZstdZipEntry.FromBytes("lib/app/payload.bin", payload),
            ZstdZipEntry.FromBytes("setup.ico", []),
        };
        ZstdZip.SortEntries(entries);
        ZstdZip.Write(zip, entries);

        Assert.Equal(ZstdZip.MethodZstd, ReadEntries(zip)["lib/app/payload.bin"].Method);
        Assert.Equal(ZstdZip.MethodDeflate, ReadEntries(zip)["setup.ico"].Method);

        using (var archive = ZipFile.OpenRead(zip)) {
            Assert.Equal(entries.Count, archive.Entries.Count);
            Assert.Equal(Nuspec, ReadText(archive.GetEntry("ZstdZipApp.nuspec")!));
            Assert.Equal(Nuspec, ReadText(archive.GetEntry("lib/app/pkg.version")!));
            Assert.Equal("<Relationships />", ReadText(archive.GetEntry("_rels/.rels")!));
            Assert.Equal(updater, ReadBytes(archive.GetEntry("lib/app/Update.exe")!));
            Assert.Empty(ReadBytes(archive.GetEntry("setup.ico")!));
            Assert.Equal(new DateTime(1980, 1, 1), archive.GetEntry("lib/app/pkg.version")!.LastWriteTime.DateTime);

            var zstdEntry = archive.GetEntry("lib/app/payload.bin")!;
            Assert.Equal(payload.Length, zstdEntry.Length);
            Assert.ThrowsAny<Exception>(() => zstdEntry.Open().Dispose());
        }

        var package = new ZipPackage(zip, loadUpdateExe: true);
        Assert.Equal("ZstdZipApp", package.Id);
        Assert.Equal("1.2.3", package.Version.ToString());
        Assert.Equal(updater, package.UpdateExeBytes);

        var outDir = Path.Combine(temp, "out");
        ZstdZip.ExtractToDirectory(null, zip, outDir);
        Assert.Equal(payload, File.ReadAllBytes(Path.Combine(outDir, "lib", "app", "payload.bin")));
    }

    [Fact]
    public void OutputIsDeterministic()
    {
        using var _ = TempUtil.GetTempDirectory(out var temp);
        var src = CreateSampleTree(temp);
        var a = Path.Combine(temp, "a.nupkg");
        var b = Path.Combine(temp, "b.nupkg");
        var c = Path.Combine(temp, "c.nupkg");

        ZstdZip.CreateFromDirectory(a, src, SmallThresholds(parallelism: 1));
        ZstdZip.CreateFromDirectory(b, src, SmallThresholds(parallelism: 16));
        ZstdZip.CreateFromDirectory(c, src, new ZstdZipWriterOptions {
            MaxParallelism = 3,
            LargeEntryThreshold = 4L << 20,
            MemoryBudget = 1 << 20,
        });

        var hashA = SHA256.HashData(File.ReadAllBytes(a));
        Assert.Equal(hashA, SHA256.HashData(File.ReadAllBytes(b)));
        Assert.Equal(hashA, SHA256.HashData(File.ReadAllBytes(c)));
    }

    [Fact]
    public void MemoryBudgetSmallerThanEntriesStillWrites()
    {
        using var _ = TempUtil.GetTempDirectory(out var temp);
        var src = CreateSampleTree(temp);
        var zip = Path.Combine(temp, "budget.nupkg");

        ZstdZip.CreateFromDirectory(zip, src, new ZstdZipWriterOptions { MemoryBudget = 64 * 1024, MaxParallelism = 4 });

        var outDir = Path.Combine(temp, "out");
        ZstdZip.ExtractToDirectory(null, zip, outDir);
        AssertTreesEqual(src, outDir);
    }

    [Fact]
    public void ForcedZip64IsReadable()
    {
        using var _ = TempUtil.GetTempDirectory(out var temp);
        var src = CreateSampleTree(temp);
        var zip = Path.Combine(temp, "zip64.nupkg");
        var options = SmallThresholds();
        options.Zip64Threshold = 0;
        options.Zip64CountThreshold = 0;

        ZstdZip.CreateFromDirectory(zip, src, options);

        var bytes = File.ReadAllBytes(zip);
        Assert.Contains(0x06064b50u, Enumerable.Range(0, bytes.Length - 3).Select(i => BitConverter.ToUInt32(bytes, i)));

        var outDir = Path.Combine(temp, "out");
        ZstdZip.ExtractToDirectory(null, zip, outDir);
        AssertTreesEqual(src, outDir);

        using var archive = ZipFile.OpenRead(zip);
        Assert.Equal(Nuspec, ReadText(archive.GetEntry("lib/app/pkg.version")!));
        Assert.Equal(File.ReadAllBytes(Path.Combine(src, "lib", "app", "Update.exe")), ReadBytes(archive.GetEntry("lib/app/Update.exe")!));
        Assert.Equal(5 * 1024 * 1024, archive.GetEntry("lib/app/nested/deeper/large_compressible.bin")!.Length);
    }

    [Fact]
    public void ExtractRejectsPathTraversal()
    {
        using var _ = TempUtil.GetTempDirectory(out var temp);
        var zip = Path.Combine(temp, "evil.nupkg");
        ZstdZip.Write(zip, [ZstdZipEntry.FromText("lib/app/../../../evil.txt", "nope")]);

        var outDir = Path.Combine(temp, "out", "inner");
        var ex = Assert.Throws<IOException>(() => ZstdZip.ExtractToDirectory(null, zip, outDir));
        Assert.Equal("IO_ExtractingResultsInOutside", ex.Message);
        Assert.False(File.Exists(Path.Combine(temp, "evil.txt")));
    }

    [Fact]
    public void ExtractDetectsCorruption()
    {
        using var _ = TempUtil.GetTempDirectory(out var temp);
        var zip = Path.Combine(temp, "corrupt.nupkg");
        var data = RandomBytes(100_000, 5);
        ZstdZip.Write(zip, [ZstdZipEntry.FromBytes("lib/app/stored.bin", data)]);
        var entry = ReadEntries(zip)["lib/app/stored.bin"];
        Assert.Equal(ZstdZip.MethodStored, entry.Method);

        var bytes = File.ReadAllBytes(zip);
        bytes[entry.LocalHeaderOffset + 30 + "lib/app/stored.bin".Length + 500] ^= 0xFF;
        File.WriteAllBytes(zip, bytes);

        Assert.Throws<InvalidDataException>(() => ZstdZip.ExtractToDirectory(null, zip, Path.Combine(temp, "out")));
    }

    [Fact]
    public void ExtractReadsArchivesFromSystemIoCompression()
    {
        using var _ = TempUtil.GetTempDirectory(out var temp);
        var src = CreateSampleTree(temp);
        var zip = Path.Combine(temp, "dotnet.zip");
        ZipFile.CreateFromDirectory(src, zip);

        var outDir = Path.Combine(temp, "out");
        ZstdZip.ExtractToDirectory(null, zip, outDir);
        AssertTreesEqual(src, outDir);
    }

    [Fact]
    public void WriterRejectsDuplicateNames()
    {
        using var _ = TempUtil.GetTempDirectory(out var temp);
        var zip = Path.Combine(temp, "dupe.nupkg");
        Assert.Throws<ArgumentException>(() => ZstdZip.Write(zip, [ZstdZipEntry.FromText("a.txt", "1"), ZstdZipEntry.FromText("a.txt", "2")]));
        Assert.False(File.Exists(zip));
    }

    private static string ReadText(ZipArchiveEntry entry)
    {
        using var reader = new StreamReader(entry.Open(), Encoding.UTF8);
        return reader.ReadToEnd();
    }

    private static byte[] ReadBytes(ZipArchiveEntry entry)
    {
        using var s = entry.Open();
        var ms = new MemoryStream();
        s.CopyTo(ms);
        return ms.ToArray();
    }
}
