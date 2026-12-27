using System.IO.Compression;
using System.Security.Cryptography;
using System.Text;
using Velopack.Core;
using Velopack.Locators;
using Velopack.Logging;
using Velopack.Sources;
using Velopack.Util;

namespace Velopack.Tests;

public class StagedDeltaUpdateTests
{
    private const string AppId = "MyCoolApp";
    private readonly ITestOutputHelper _output;

    public StagedDeltaUpdateTests(ITestOutputHelper output)
    {
        _output = output;
    }

    [Fact]
    public async Task DeltaUpdateIsStagedNextToTheInstall()
    {
        using var logger = _output.BuildLoggerFor<StagedDeltaUpdateTests>();
        using var install = new Install(logger.ToVelopackLogger());
        install.AddStandardFeed();
        var um = install.Manager(args => install.StageOk(args));

        var info = await um.CheckForUpdatesAsync();
        Assert.NotNull(info);
        Assert.Equal(["1.1.0", "1.2.0"], info.DeltasToTarget.Select(d => d.Version.ToString()));
        Assert.Equal("1.0.0", info.BaseRelease?.Version.ToString());
        Assert.Equal("1.0.0", install.Source.LastLocalRelease?.Version.ToString());

        await um.DownloadUpdatesAsync(info);

        var run = Assert.Single(um.Runs);
        Assert.Equal(
            [
                "stage",
                "--old-dir", install.AppDir,
                "--delta", Path.Combine(install.PackagesDir, "MyCoolApp-1.1.0-delta.nupkg"),
                "--delta", Path.Combine(install.PackagesDir, "MyCoolApp-1.2.0-delta.nupkg"),
                "--output-dir", install.StagedDir("1.2.0"),
                "--rootDir", install.Root,
            ],
            run);
        Assert.True(Directory.Exists(install.StagedDir("1.2.0")));
        Assert.Equal(["MyCoolApp-1.1.0-delta.nupkg", "MyCoolApp-1.2.0-delta.nupkg"], install.Source.Downloaded.OrderBy(x => x));
        Assert.Empty(Directory.GetFiles(install.PackagesDir, "*.nupkg"));
        Assert.Empty(Directory.GetFileSystemEntries(install.PackagesDir, "*.partial"));
        Assert.Equal("old updater", File.ReadAllText(install.UpdateExe));

        var pending = um.UpdatePendingRestart;
        Assert.NotNull(pending);
        Assert.Equal("1.2.0", pending.Version.ToString());
        Assert.Equal("MyCoolApp-1.2.0-full.nupkg", pending.FileName);
        Assert.Equal(VelopackAssetType.Full, pending.Type);
    }

    [Fact]
    public async Task StagedUpdaterReplacesTheInstalledOne()
    {
        using var logger = _output.BuildLoggerFor<StagedDeltaUpdateTests>();
        using var install = new Install(logger.ToVelopackLogger());
        install.AddStandardFeed();
        var um = install.Manager(args => install.StageOk(args, rootUpdater: "new updater"));

        var info = await um.CheckForUpdatesAsync();
        await um.DownloadUpdatesAsync(info!);

        Assert.True(Directory.Exists(install.StagedDir("1.2.0")));
        Assert.Equal("new updater", File.ReadAllText(install.UpdateExe));
    }

    [Theory]
    [InlineData("not-windows")]
    [InlineData("no-manifest")]
    [InlineData("too-many")]
    [InlineData("too-large")]
    [InlineData("no-updater")]
    [InlineData("stage-fails")]
    [InlineData("stage-leaves-nothing")]
    [InlineData("stage-throws")]
    public async Task FullReleaseIsDownloadedWhenDeltasCannotBeStaged(string reason)
    {
        Assert.SkipWhen(reason == "no-manifest" && VelopackRuntimeInfo.IsOSX, "A macOS app is staged without an installed manifest.");
        using var logger = _output.BuildLoggerFor<StagedDeltaUpdateTests>();
        using var install = new Install(logger.ToVelopackLogger(), withManifest: reason != "no-manifest", withUpdateExe: reason != "no-updater");
        install.AddStandardFeed(largeDelta: reason == "too-large");
        var options = new UpdateOptions { MaximumDeltasBeforeFallback = reason == "too-many" ? 1 : 10 };
        var um = install.Manager(
            args => reason switch {
                "stage-fails" => 1,
                "stage-leaves-nothing" => 0,
                "stage-throws" => throw new InvalidOperationException("updater could not start"),
                _ => install.StageOk(args),
            },
            options);
        um.Windows = reason != "not-windows";

        var info = await um.CheckForUpdatesAsync();
        Assert.NotNull(info);
        if (reason == "not-windows") {
            Assert.Empty(info.DeltasToTarget);
            // a caller-built update with deltas is downloaded in full too
            var feed = install.Source.Assets;
            info = new UpdateInfo(
                info.TargetFullRelease,
                false,
                feed.Single(a => a.Type == VelopackAssetType.Full && a.Version.ToString() == "1.0.0"),
                feed.Where(a => a.Type == VelopackAssetType.Delta).ToArray());
        }

        Assert.Equal(2, info.DeltasToTarget.Length);
        await um.DownloadUpdatesAsync(info);

        var stageExpected = reason is "stage-fails" or "stage-leaves-nothing" or "stage-throws";
        Assert.Equal(stageExpected ? 1 : 0, um.Runs.Count);
        var expectedDownloads = stageExpected
            ? new[] { "MyCoolApp-1.1.0-delta.nupkg", "MyCoolApp-1.2.0-delta.nupkg", "MyCoolApp-1.2.0-full.nupkg" }
            : new[] { "MyCoolApp-1.2.0-full.nupkg" };
        Assert.Equal(expectedDownloads, install.Source.Downloaded.OrderBy(x => x));

        Assert.False(Directory.Exists(install.StagedDir("1.2.0")));
        Assert.Equal([Path.Combine(install.PackagesDir, "MyCoolApp-1.2.0-full.nupkg")], Directory.GetFiles(install.PackagesDir, "*.nupkg"));
        Assert.Empty(Directory.GetFileSystemEntries(install.PackagesDir, "*.partial"));
        // a macOS updater sits inside the bundle and is replaced with it
        if (VelopackRuntimeInfo.IsWindows) {
            Assert.Equal("full updater 1.2.0", File.ReadAllText(install.UpdateExe));
        } else {
            Assert.Equal(reason != "no-updater", File.Exists(install.UpdateExe));
        }
        Assert.Equal("1.2.0", um.UpdatePendingRestart?.Version.ToString());
    }

    [Fact]
    public async Task CancellingTheStageDoesNotFallBackToAFullDownload()
    {
        using var logger = _output.BuildLoggerFor<StagedDeltaUpdateTests>();
        using var install = new Install(logger.ToVelopackLogger());
        install.AddStandardFeed();
        using var cts = new CancellationTokenSource();
        var um = install.Manager(
            args => {
                cts.Cancel();
                throw new OperationCanceledException(cts.Token);
            });

        var info = await um.CheckForUpdatesAsync();
        await Assert.ThrowsAnyAsync<OperationCanceledException>(() => um.DownloadUpdatesAsync(info!, null, cts.Token));

        Assert.DoesNotContain("MyCoolApp-1.2.0-full.nupkg", install.Source.Downloaded);
        Assert.False(Directory.Exists(install.StagedDir("1.2.0")));
        Assert.Empty(Directory.GetFiles(install.PackagesDir, "*.nupkg"));
    }

    [Theory]
    [InlineData(true)]
    [InlineData(false)]
    public async Task AnUpdateAlreadyOnDiskIsNotDownloadedAgain(bool staged)
    {
        using var logger = _output.BuildLoggerFor<StagedDeltaUpdateTests>();
        using var install = new Install(logger.ToVelopackLogger());
        install.AddStandardFeed();
        if (staged) {
            install.WriteStaged("1.2.0");
        } else {
            File.WriteAllBytes(Path.Combine(install.PackagesDir, "MyCoolApp-1.2.0-full.nupkg"), BuildNupkg("1.2.0"));
        }

        var um = install.Manager(args => install.StageOk(args));
        var info = await um.CheckForUpdatesAsync();
        await um.DownloadUpdatesAsync(info!);

        Assert.Empty(install.Source.Downloaded);
        Assert.Empty(um.Runs);
        Assert.Equal("1.2.0", um.UpdatePendingRestart?.Version.ToString());
    }

    [Fact]
    public void PendingUpdateIsReadFromAStagedFolder()
    {
        using var logger = _output.BuildLoggerFor<StagedDeltaUpdateTests>();
        using var install = new Install(logger.ToVelopackLogger());
        install.WriteStaged("1.2.0", releaseNotes: "# notes");
        // an unfinished stage is never pending
        var partialApp = Directory.CreateDirectory(Path.Combine(install.PackagesDir, "MyCoolApp-1.3.0-full.staged.partial", "app"));
        File.WriteAllText(Path.Combine(partialApp.FullName, "pkg.version"), Nuspec("1.3.0"));

        var pending = install.Manager(args => 0).UpdatePendingRestart;
        Assert.NotNull(pending);
        Assert.Equal("1.2.0", pending.Version.ToString());
        Assert.Equal(AppId, pending.PackageId);
        Assert.Equal(VelopackAssetType.Full, pending.Type);
        Assert.Equal("MyCoolApp-1.2.0-full.nupkg", pending.FileName);
        Assert.Equal("# notes", pending.NotesMarkdown);
    }

    [Fact]
    public void StagedFolderNotNewerThanTheInstallIsNotPending()
    {
        using var logger = _output.BuildLoggerFor<StagedDeltaUpdateTests>();
        using var install = new Install(logger.ToVelopackLogger());
        install.WriteStaged("1.0.0");
        Assert.Null(install.Manager(args => 0).UpdatePendingRestart);
    }

    [Theory]
    [InlineData("staged", false)]
    [InlineData("package", false)]
    [InlineData("both", false)]
    [InlineData("staged", true)]
    [InlineData("package", true)]
    [InlineData("both", true)]
    public void ApplyPassesTheStagedFolderOrThePackage(string onDisk, bool explicitAsset)
    {
        using var logger = _output.BuildLoggerFor<StagedDeltaUpdateTests>();
        using var install = new Install(logger.ToVelopackLogger());
        var nupkg = Path.Combine(install.PackagesDir, "MyCoolApp-1.2.0-full.nupkg");
        if (onDisk != "package") install.WriteStaged("1.2.0");
        if (onDisk != "staged") File.WriteAllBytes(nupkg, BuildNupkg("1.2.0"));

        var um = install.Manager(args => 0);
        var toApply = explicitAsset
            ? new VelopackAsset {
                PackageId = AppId, Version = SemanticVersion.Parse("1.2.0"), Type = VelopackAssetType.Full,
                FileName = "https://example.com/1.2.0/MyCoolApp-1.2.0-full.nupkg",
            }
            : null;
        um.WaitExitThenApplyUpdates(toApply, silent: true, restart: false);

        var (exe, args) = Assert.Single(install.Locator.Recorder.Started);
        Assert.Equal(install.UpdateExe, exe);
        var ix = args.IndexOf("--package");
        Assert.True(ix >= 0, "no --package in: " + string.Join(" ", args));
        Assert.Equal(onDisk == "package" ? nupkg : install.StagedDir("1.2.0"), args[ix + 1]);
        Assert.Equal("apply", args[args.IndexOf("--silent") + 1]);
    }

    [Fact]
    public void CleanupKeepsOnlyThePendingUpdate()
    {
        using var logger = _output.BuildLoggerFor<StagedDeltaUpdateTests>();
        using var install = new Install(logger.ToVelopackLogger());
        var keep = install.WriteStaged("1.2.0");
        var other = install.WriteStaged("1.1.0");
        var stagingLeftover = Directory.CreateDirectory(Path.Combine(install.PackagesDir, "MyCoolApp-1.3.0-full.staged.partial")).FullName;
        var downloadLeftover = Path.Combine(install.PackagesDir, "MyCoolApp-1.3.0-full.nupkg.partial");
        var oldFull = Path.Combine(install.PackagesDir, "MyCoolApp-1.0.0-full.nupkg");
        var delta = Path.Combine(install.PackagesDir, "MyCoolApp-1.2.0-delta.nupkg");
        File.WriteAllText(downloadLeftover, "x");
        File.WriteAllBytes(oldFull, BuildNupkg("1.0.0"));
        File.WriteAllText(delta, "x");
        var betaId = Path.Combine(install.PackagesDir, ".betaId");
        File.WriteAllText(betaId, Guid.NewGuid().ToString("N"));
        var temp = Directory.CreateDirectory(Path.Combine(install.PackagesDir, "VelopackTemp")).FullName;

        // the startup cleanup leaves unfinished downloads alone
        install.Locator.DeletePackagesExcept(keep, includePartials: false);
        Assert.True(Directory.Exists(keep));
        Assert.False(Directory.Exists(other));
        Assert.False(File.Exists(oldFull));
        Assert.False(File.Exists(delta));
        Assert.True(Directory.Exists(stagingLeftover));
        Assert.True(File.Exists(downloadLeftover));

        install.Manager(args => 0).Clean(keep);
        Assert.True(Directory.Exists(keep));
        Assert.False(Directory.Exists(stagingLeftover));
        Assert.False(File.Exists(downloadLeftover));
        Assert.True(File.Exists(betaId));
        Assert.True(Directory.Exists(temp));
    }

    [Fact]
    public async Task UpdaterProcessReportsItsExitCode()
    {
        Assert.SkipUnless(VelopackRuntimeInfo.IsWindows, "Windows only");
        using var logger = _output.BuildLoggerFor<StagedDeltaUpdateTests>();
        using var install = new Install(logger.ToVelopackLogger());
        var um = new UpdateManager(install.Source, null, install.Locator);
        var exit = await um.RunUpdaterAsync(CmdExe, ["/c", "exit", "3"], TimeSpan.FromMinutes(1), CancellationToken.None);
        Assert.Equal(3, exit);
    }

    [Fact]
    public async Task UpdaterProcessIsStoppedOnTimeoutAndCancel()
    {
        Assert.SkipUnless(VelopackRuntimeInfo.IsWindows, "Windows only");
        using var logger = _output.BuildLoggerFor<StagedDeltaUpdateTests>();
        using var install = new Install(logger.ToVelopackLogger());
        var um = new UpdateManager(install.Source, null, install.Locator);
        string[] slow = ["/c", "ping", "-n", "30", "127.0.0.1"];

        var sw = System.Diagnostics.Stopwatch.StartNew();
        await Assert.ThrowsAsync<TimeoutException>(() => um.RunUpdaterAsync(CmdExe, slow, TimeSpan.FromSeconds(1), CancellationToken.None));
        using var cts = new CancellationTokenSource(TimeSpan.FromSeconds(1));
        await Assert.ThrowsAnyAsync<OperationCanceledException>(() => um.RunUpdaterAsync(CmdExe, slow, TimeSpan.FromMinutes(1), cts.Token));
        Assert.True(sw.Elapsed < TimeSpan.FromSeconds(20), $"took {sw.Elapsed}");
    }

    private static string CmdExe => Path.Combine(Environment.SystemDirectory, "cmd.exe");

    private static string Nuspec(string version, string releaseNotes = null)
    {
        var notes = releaseNotes == null ? "" : $"<releaseNotes>{releaseNotes}</releaseNotes>";
        return $"""
            <?xml version="1.0" encoding="utf-8"?>
            <package xmlns="http://schemas.microsoft.com/packaging/2010/07/nuspec.xsd">
              <metadata>
                <id>{AppId}</id>
                <version>{version}</version>
                <title>{AppId}</title>
                <authors>Tests</authors>
                <description>{AppId}</description>
                {notes}
              </metadata>
            </package>
            """;
    }

    private static byte[] BuildNupkg(string version)
    {
        using var ms = new MemoryStream();
        using (var zip = new ZipArchive(ms, ZipArchiveMode.Create, true)) {
            using (var w = new StreamWriter(zip.CreateEntry(AppId + ".nuspec").Open())) {
                w.Write(Nuspec(version));
            }
            using (var w = new StreamWriter(zip.CreateEntry("lib/app/Update.exe").Open())) {
                w.Write("full updater " + version);
            }
        }
        return ms.ToArray();
    }

    private sealed class Install : IDisposable
    {
        private readonly IDisposable _temp;
        private readonly Dictionary<string, byte[]> _files = new();
        public readonly string Root;
        public string PackagesDir { get; }
        public string AppDir { get; }
        public string UpdateExe { get; }
        public FakeReleaseSource Source { get; }
        public RecordingLocator Locator { get; }

        /// <summary>
        /// On Windows, a root holding Update.exe and the current folder. On macOS, a .app holding the updater, whose
        /// manifest is not a file, with the packages folder beside it.
        /// </summary>
        public Install(IVelopackLogger log, bool withManifest = true, bool withUpdateExe = true)
        {
            _temp = TempUtil.GetTempDirectory(out var temp);
            PackagesDir = Directory.CreateDirectory(Path.Combine(temp, "packages")).FullName;
            string contentDir;
            if (VelopackRuntimeInfo.IsOSX) {
                Root = AppDir = Directory.CreateDirectory(Path.Combine(temp, AppId + ".app")).FullName;
                contentDir = Directory.CreateDirectory(Path.Combine(Root, "Contents", "MacOS")).FullName;
                UpdateExe = Path.Combine(contentDir, "UpdateMac");
            } else {
                Root = temp;
                AppDir = contentDir = Directory.CreateDirectory(Path.Combine(Root, "current")).FullName;
                UpdateExe = Path.Combine(Root, "Update.exe");
                if (withManifest) File.WriteAllText(Path.Combine(AppDir, "pkg.manifest"), "pkgmanifest 1\n");
            }

            WriteVersion(AppDir, Nuspec("1.0.0"));
            if (withUpdateExe) File.WriteAllText(UpdateExe, "old updater");
            Source = new FakeReleaseSource(_files);
            Locator = new RecordingLocator(AppId, "1.0.0", PackagesDir, contentDir, Root, UpdateExe, log);
        }

        private static void WriteVersion(string appDir, string nuspec)
        {
            var path = CoreUtil.GetAppVersionFile(appDir);
            Directory.CreateDirectory(Path.GetDirectoryName(path)!);
            File.WriteAllText(path, nuspec);
        }

        public void AddStandardFeed(bool largeDelta = false)
        {
            Add("1.0.0", VelopackAssetType.Full, BuildNupkg("1.0.0"));
            Add("1.1.0", VelopackAssetType.Full, BuildNupkg("1.1.0"));
            Add("1.1.0", VelopackAssetType.Delta, Encoding.UTF8.GetBytes("delta 1.1.0"));
            Add("1.2.0", VelopackAssetType.Full, BuildNupkg("1.2.0"));
            Add("1.2.0", VelopackAssetType.Delta, largeDelta ? new byte[64 * 1024] : Encoding.UTF8.GetBytes("delta 1.2.0"));
        }

        private void Add(string version, VelopackAssetType type, byte[] bytes)
        {
            var name = $"{AppId}-{version}-{(type == VelopackAssetType.Full ? "full" : "delta")}.nupkg";
            _files[name] = bytes;
            Source.Assets.Add(
                new VelopackAsset {
                    PackageId = AppId,
                    Version = SemanticVersion.Parse(version),
                    Type = type,
                    FileName = name,
                    Size = bytes.Length,
                    SHA1 = Convert.ToHexString(SHA1.HashData(bytes)),
                    SHA256 = Convert.ToHexString(SHA256.HashData(bytes)),
                });
        }

        public string StagedDir(string version) => Path.Combine(PackagesDir, $"{AppId}-{version}-full.staged");

        public string WriteStaged(string version, string releaseNotes = null)
        {
            var dir = StagedDir(version);
            var app = Directory.CreateDirectory(Path.Combine(dir, "app"));
            WriteVersion(app.FullName, Nuspec(version, releaseNotes));
            return dir;
        }

        // what a successful stage leaves behind
        public int StageOk(IReadOnlyList<string> args, string rootUpdater = null)
        {
            var output = args[args.ToList().IndexOf("--output-dir") + 1];
            var version = Path.GetFileName(output).Split('-')[1];
            WriteStaged(version);
            if (rootUpdater != null) {
                var root = Directory.CreateDirectory(Path.Combine(output, "root"));
                File.WriteAllText(Path.Combine(root.FullName, "Update.exe"), rootUpdater);
            }
            return 0;
        }

        public FakeStageUpdateManager Manager(Func<IReadOnlyList<string>, int> stage, UpdateOptions options = null)
        {
            return new FakeStageUpdateManager(Source, options, Locator, stage);
        }

        public void Dispose() => _temp.Dispose();
    }

    private sealed class FakeReleaseSource : IUpdateSource
    {
        private readonly Dictionary<string, byte[]> _files;
        public List<VelopackAsset> Assets { get; } = new();
        public List<string> Downloaded { get; } = new();
        public VelopackAsset LastLocalRelease { get; private set; }

        public FakeReleaseSource(Dictionary<string, byte[]> files)
        {
            _files = files;
        }

        public Task<VelopackAssetFeed> GetReleaseFeed(IVelopackLogger logger, string appId, string channel, Guid? stagingId = null,
            VelopackAsset latestLocalRelease = null)
        {
            LastLocalRelease = latestLocalRelease;
            return Task.FromResult(new VelopackAssetFeed { Assets = Assets.ToArray() });
        }

        public Task DownloadReleaseEntry(IVelopackLogger logger, VelopackAsset releaseEntry, string localFile, Action<int> progress,
            CancellationToken cancelToken = default)
        {
            cancelToken.ThrowIfCancellationRequested();
            lock (Downloaded) Downloaded.Add(releaseEntry.FileName);
            File.WriteAllBytes(localFile, _files[releaseEntry.FileName]);
            progress(100);
            return Task.CompletedTask;
        }
    }

    private sealed class FakeStageUpdateManager : UpdateManager
    {
        private readonly Func<IReadOnlyList<string>, int> _stage;
        public List<IReadOnlyList<string>> Runs { get; } = new();
        public bool Windows { get; set; } = true;

        public FakeStageUpdateManager(IUpdateSource source, UpdateOptions options, IVelopackLocator locator, Func<IReadOnlyList<string>, int> stage)
            : base(source, options, locator)
        {
            _stage = stage;
        }

        internal override bool SupportsDeltaUpdates => Windows;

        internal override Task<int> RunUpdaterAsync(string updateExe, IReadOnlyList<string> args, TimeSpan timeout, CancellationToken cancelToken)
        {
            Runs.Add(args.ToArray());
            return Task.FromResult(_stage(args));
        }

        public void Clean(string pathToKeep) => CleanPackagesExcept(pathToKeep);
    }

    private sealed class RecordingProcess : IProcessImpl
    {
        public List<(string Exe, List<string> Args)> Started { get; } = new();
        public string GetCurrentProcessPath() => throw new NotSupportedException();
        public uint GetCurrentProcessId() => 0;
        public void StartProcess(string exePath, IEnumerable<string> args, string workDir, bool showWindow) => Started.Add((exePath, args.ToList()));
        public void Exit(int exitCode) { }
    }

    private sealed class RecordingLocator : TestVelopackLocator
    {
        public RecordingProcess Recorder { get; } = new();

        public RecordingLocator(string appId, string version, string packagesDir, string appDir, string rootDir, string updateExe, IVelopackLogger logger)
            : base(appId, version, packagesDir, appDir, rootDir, updateExe, null, logger)
        {
        }

        public override IProcessImpl Process => Recorder;
    }
}
