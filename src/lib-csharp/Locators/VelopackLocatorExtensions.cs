using System;
using System.IO;
using System.Linq;
using Velopack.Logging;
using Velopack.NuGet;
using Velopack.Util;

namespace Velopack.Locators
{
    /// <summary>
    /// An interface describing where Velopack can find key folders and files.
    /// </summary>
    internal static class VelopackLocatorExtensions
    {
        /// <summary>
        /// Get the file path that should be used for storing <paramref name="velopackAsset"/> in the local
        /// <see cref="IVelopackLocator.PackagesDir"/>
        /// </summary>
        public static string GetLocalPackagePath(this IVelopackLocator locator, VelopackAsset velopackAsset)
        {
            return Path.Combine(locator.PackagesDir!, PathUtil.GetSafeFilename(velopackAsset.FileName));
        }

        /// <summary>
        /// The folder a delta update to <paramref name="velopackAsset"/> is staged in: its local package path
        /// with <c>.staged</c> in place of <c>.nupkg</c>.
        /// </summary>
        public static string GetLocalStagedPath(this IVelopackLocator locator, VelopackAsset velopackAsset)
        {
            return Path.Combine(locator.PackagesDir!, GetStagedDirName(PathUtil.GetSafeFilename(velopackAsset.FileName)));
        }

        /// <summary>
        /// The staged folder or package file holding <paramref name="velopackAsset"/> on disk, the staged
        /// folder winning when both exist, or null when neither does.
        /// </summary>
        public static string? GetPendingUpdatePath(this IVelopackLocator locator, VelopackAsset velopackAsset)
        {
            var staged = locator.GetLocalStagedPath(velopackAsset);
            if (Directory.Exists(staged)) return staged;
            var pkg = locator.GetLocalPackagePath(velopackAsset);
            if (File.Exists(pkg)) return pkg;
            return null;
        }

        public static string GetStagedDirName(string packageFileName)
        {
            return StripPackageExtension(packageFileName) + CoreUtil.StagedUpdateExtension;
        }

        public static string GetPackageFileNameForStagedDir(string stagedDirName)
        {
            var name = stagedDirName.EndsWith(CoreUtil.StagedUpdateExtension, StringComparison.OrdinalIgnoreCase)
                ? stagedDirName.Substring(0, stagedDirName.Length - CoreUtil.StagedUpdateExtension.Length)
                : stagedDirName;
            return name + NugetUtil.PackageExtension;
        }

        private static string StripPackageExtension(string fileName)
        {
            return fileName.EndsWith(NugetUtil.PackageExtension, StringComparison.OrdinalIgnoreCase)
                ? fileName.Substring(0, fileName.Length - NugetUtil.PackageExtension.Length)
                : fileName;
        }

        /// <summary>
        /// Deletes every package and staged update in the packages dir except <paramref name="pathToKeep"/>,
        /// and with <paramref name="includePartials"/> every unfinished download or staging too.
        /// </summary>
        public static void DeletePackagesExcept(this IVelopackLocator locator, string? pathToKeep, bool includePartials)
        {
            var log = locator.Log;
            var packagesDir = locator.PackagesDir;
            if (packagesDir == null || !Directory.Exists(packagesDir)) return;

            void delete(string path)
            {
                if (pathToKeep != null && PathUtil.FullPathEquals(path, pathToKeep)) return;
                try {
                    IoUtil.DeleteFileOrDirectoryHard(path);
                    log.Trace(path + " deleted.");
                } catch (Exception ex) {
                    log.Warn(ex, "Failed to delete: " + path);
                }
            }

            foreach (var f in Directory.EnumerateFiles(packagesDir, "*" + NugetUtil.PackageExtension).ToArray()) delete(f);
            foreach (var d in Directory.EnumerateDirectories(packagesDir, "*" + CoreUtil.StagedUpdateExtension).ToArray()) delete(d);

            if (includePartials) {
                foreach (var f in Directory.EnumerateFiles(packagesDir, "*.partial").ToArray()) delete(f);
                foreach (var d in Directory.EnumerateDirectories(packagesDir, "*.partial").ToArray()) delete(d);
            }
        }
    }
}
