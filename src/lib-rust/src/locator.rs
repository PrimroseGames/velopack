use crate::{
    bundle::{self, Manifest},
    file_manifest::VERSION_FILE_NAME,
    lockfile::LockFile,
    misc, Error,
};
use semver::Version;
use std::path::{Path, PathBuf};
use uuid::Uuid;

#[cfg(windows)]
use crate::known_path::get_local_app_data;

bitflags::bitflags! {
    #[derive(Debug, Clone, Copy, PartialEq, Eq, Hash)]
    /// ShortcutLocationFlags is a bitflags enumeration of system shortcut locations.
    pub struct ShortcutLocationFlags: u32 {
        /// No shortcut.
        const NONE = 0;
        /// Start Menu shortcut inside a PackAuthor folder.
        const START_MENU = 1 << 0;
        /// Desktop shortcut.
        const DESKTOP = 1 << 1;
        /// Startup shortcut.
        const STARTUP = 1 << 2;
        //const APP_ROOT = 1 << 3,
        /// Start Menu shortcut at the root level (not inside an author/publisher folder).
        const START_MENU_ROOT = 1 << 4;
        /// User pinned to taskbar shortcut.
        const USER_PINNED = 1 << 5;
    }
}

impl ShortcutLocationFlags {
    /// Parses a string containing comma or semicolon delimited shortcut flags.
    pub fn from_string(input: &str) -> ShortcutLocationFlags {
        let mut flags = ShortcutLocationFlags::NONE;
        for part in input.split([',', ';']) {
            match part.trim().to_lowercase().as_str() {
                "none" => flags |= ShortcutLocationFlags::NONE,
                "startmenu" => flags |= ShortcutLocationFlags::START_MENU,
                "desktop" => flags |= ShortcutLocationFlags::DESKTOP,
                "startup" => flags |= ShortcutLocationFlags::STARTUP,
                "startmenuroot" => flags |= ShortcutLocationFlags::START_MENU_ROOT,
                _ => warn!("Warning: Unrecognized shortcut flag `{}`", part.trim()),
            }
        }
        flags
    }
}

/// VelopackLocator provides some utility functions for locating the current app important paths (eg. path to packages, update binary, and so forth).
#[allow(non_snake_case)]
#[derive(serde::Serialize, serde::Deserialize, Debug, Clone, Default)]
pub struct VelopackLocatorConfig {
    /// The root directory of the current app, or the path to the AppImage file on Linux.
    pub RootAppDir: PathBuf,
    /// The path to the Update.exe binary.
    pub UpdateExePath: PathBuf,
    /// The path to the packages' directory.
    pub PackagesDir: PathBuf,
    /// The current app manifest.
    pub ManifestPath: PathBuf,
    /// The directory containing the application's user binaries.
    pub CurrentBinaryDir: PathBuf,
    /// Whether the current application is portable or installed.
    pub IsPortable: bool,
}

impl VelopackLocatorConfig {
    /// Load and parse the current app manifest from the manifest_path field. This will return an error if the manifest is missing.
    pub fn load_manifest(&self) -> Result<Manifest, Error> {
        read_current_manifest(&self.ManifestPath)
    }
}

/// VelopackLocator provides some utility functions for locating the current app important paths
#[derive(Clone)]
pub struct VelopackLocator {
    paths: VelopackLocatorConfig,
    manifest: Manifest,
}

impl TryFrom<VelopackLocatorConfig> for VelopackLocator {
    type Error = Error;
    fn try_from(config: VelopackLocatorConfig) -> Result<Self, Self::Error> {
        VelopackLocator::new(&config)
    }
}

impl TryFrom<&VelopackLocatorConfig> for VelopackLocator {
    type Error = Error;
    fn try_from(config: &VelopackLocatorConfig) -> Result<Self, Self::Error> {
        VelopackLocator::new(config)
    }
}

impl TryFrom<LocationContext> for VelopackLocator {
    type Error = Error;
    fn try_from(context: LocationContext) -> Result<Self, Self::Error> {
        auto_locate_app_manifest(context)
    }
}

impl TryFrom<&LocationContext> for VelopackLocator {
    type Error = Error;
    fn try_from(context: &LocationContext) -> Result<Self, Self::Error> {
        auto_locate_app_manifest(context.clone())
    }
}

impl VelopackLocator {
    /// Creates a new VelopackLocator from the given paths, trying to auto-detect the manifest.
    pub fn new(config: &VelopackLocatorConfig) -> Result<VelopackLocator, Error> {
        if !config.UpdateExePath.exists() {
            return Err(Error::NotInstalled(format!(
                "Update.exe does not exist in the expected path ({})",
                config.UpdateExePath.display()
            )));
        }
        if !config.ManifestPath.exists() {
            return Err(Error::NotInstalled(format!(
                "Manifest file does not exist in the expected path ({})",
                config.ManifestPath.display()
            )));
        }

        let manifest = read_current_manifest(&config.ManifestPath)?;
        Ok(Self::new_with_manifest(config.clone(), manifest))
    }

    /// Creates a new VelopackLocator from the given paths and manifest.
    #[cfg(windows)]
    pub fn new_with_manifest(mut paths: VelopackLocatorConfig, manifest: Manifest) -> Self {
        let root = paths.RootAppDir.clone();
        let default_packages_dir = root.join("packages");
        let has_custom_packages_dir = paths.PackagesDir != default_packages_dir;

        if has_custom_packages_dir {
            // A custom PackagesDir was provided (e.g. via --packageDir)
            if misc::is_directory_writable(&paths.PackagesDir) {
                info!("Using custom packages directory (writable): {}", paths.PackagesDir.display());
            } else {
                warn!(
                    "Custom packages directory is not writable, falling through to standard logic: {}",
                    paths.PackagesDir.display()
                );
                // Fall through to standard logic below
                paths.PackagesDir = default_packages_dir.clone();
            }
        }

        // Standard logic: only run if we don't have a valid custom dir
        if paths.PackagesDir == default_packages_dir {
            let is_writable = misc::is_directory_writable(&root);
            info!("Root directory '{}' writable: {}", root.display(), is_writable);

            if is_writable {
                paths.PackagesDir = root.join("packages");
                info!("Using root packages directory: {}", paths.PackagesDir.display());
            } else if let Ok(app_data) = get_local_app_data() {
                let fallback_base = app_data.join(&manifest.id);
                paths.PackagesDir = fallback_base.join("packages");
                paths.UpdateExePath = fallback_base.join("Update.exe");
                info!("Using fallback directory: {}", fallback_base.display());

                if let Err(e) = std::fs::create_dir_all(&paths.PackagesDir) {
                    error!("Unable to create fallback packages directory: {}", e);
                }

                // If the fallback Update.exe doesn't exist yet (e.g. first launch after MSI install),
                // copy it from the root directory so UpdateExePath always points to an existing file.
                let root_update_exe = root.join("Update.exe");
                if !paths.UpdateExePath.exists() && root_update_exe.exists() {
                    match std::fs::copy(&root_update_exe, &paths.UpdateExePath) {
                        Ok(_) => info!("Copied Update.exe from root to fallback: {}", paths.UpdateExePath.display()),
                        Err(e) => error!("Failed to copy Update.exe to fallback path: {}", e),
                    }
                }
            } else {
                error!("Root directory is not writable and LocalAppData is unavailable. Updates may not work correctly.");
            }
        }

        Self { paths, manifest }
    }

    /// Creates a new VelopackLocator from the given paths and manifest.
    #[cfg(not(windows))]
    pub fn new_with_manifest(paths: VelopackLocatorConfig, manifest: Manifest) -> Self {
        Self { paths, manifest }
    }

    /// Returns the path to the current app's packages directory.
    pub fn get_packages_dir(&self) -> PathBuf {
        self.paths.PackagesDir.clone()
    }

    /// Returns the path to the ideal local nupkg path.
    pub fn get_ideal_local_nupkg_path(&self, id: Option<&str>, version: Option<Version>) -> PathBuf {
        let id = id.unwrap_or(&self.manifest.id);
        let version = version.unwrap_or(self.manifest.version.clone());
        self.paths.PackagesDir.join(format!("{}-{}-full.nupkg", id, version))
    }

    /// Returns the path to the current app temporary directory.
    pub fn get_temp_dir_root(&self) -> PathBuf {
        self.paths.PackagesDir.join("VelopackTemp")
    }

    /// Get the name of a new temporary directory inside get_temp_dir_root() with a random 16-character suffix.
    pub fn get_temp_dir_rand16(&self) -> PathBuf {
        self.get_temp_dir_root().join("tmp_".to_string() + &misc::random_string(16))
    }

    /// Returns the root directory of the current app.
    #[cfg(not(target_os = "linux"))]
    pub fn get_root_dir(&self) -> PathBuf {
        self.paths.RootAppDir.clone()
    }

    /// Returns the path to the AppImage file on Linux.
    #[cfg(target_os = "linux")]
    pub fn get_appimage_path(&self) -> PathBuf {
        self.paths.RootAppDir.clone()
    }

    /// Returns the path to the current app's Update.exe binary.
    pub fn get_update_path(&self) -> PathBuf {
        self.paths.UpdateExePath.clone()
    }

    /// Returns the path to the current app's main executable.
    pub fn get_main_exe_path(&self) -> PathBuf {
        self.paths.CurrentBinaryDir.join(&self.manifest.main_exe)
    }

    /// Returns the path to the current app's user binary directory.
    pub fn get_current_bin_dir(&self) -> PathBuf {
        self.paths.CurrentBinaryDir.clone()
    }

    /// Returns the folder that holds what a package's `lib/app/` holds: the .app bundle on macOS, the current binary
    /// directory elsewhere. Deltas are staged against it.
    pub fn get_installed_app_dir(&self) -> PathBuf {
        #[cfg(target_os = "macos")]
        {
            self.paths.RootAppDir.clone()
        }
        #[cfg(not(target_os = "macos"))]
        {
            self.paths.CurrentBinaryDir.clone()
        }
    }

    /// Returns a clone of the current app's manifest.
    pub fn get_manifest(&self) -> Manifest {
        self.manifest.clone()
    }

    /// Returns the current app's version.
    pub fn get_manifest_version(&self) -> Version {
        self.manifest.version.clone()
    }

    /// Returns unique identifier for this user which is used to calculate whether this user is eligible for staged roll outs.
    pub fn get_staged_user_id(&self) -> String {
        self.get_or_create_staged_user_id().clone()
    }

    /// Returns the current app's version as a string containing all parts.
    pub fn get_manifest_version_full_string(&self) -> String {
        self.manifest.version.to_string()
    }

    /// Returns the current app's version as a string in short format (eg. '1.2.3'),
    /// not including any semver release groups etc.
    pub fn get_manifest_version_short_string(&self) -> String {
        let ver = &self.manifest.version;
        format!("{}.{}.{}", ver.major, ver.minor, ver.patch)
    }

    /// Returns the current app package channel.
    pub fn get_manifest_channel(&self) -> String {
        self.manifest.channel.clone()
    }

    /// Returns the current app's Id.
    pub fn get_manifest_id(&self) -> String {
        self.manifest.id.clone()
    }

    /// Returns the current app's friendly / display name.
    pub fn get_manifest_title(&self) -> String {
        self.manifest.title.clone()
    }

    /// Returns the current app authors / publishers string.
    pub fn get_manifest_authors(&self) -> String {
        self.manifest.authors.clone()
    }

    /// Returns a flags enumeration of desired shortcut locations, or NONE if no shortcuts are desired.
    pub fn get_manifest_shortcut_locations(&self) -> ShortcutLocationFlags {
        if self.manifest.shortcut_locations.is_empty() {
            return ShortcutLocationFlags::NONE;
        }
        if self.manifest.shortcut_locations.eq_ignore_ascii_case("none") {
            return ShortcutLocationFlags::NONE;
        }
        ShortcutLocationFlags::from_string(&self.manifest.shortcut_locations)
    }

    /// Returns the desired shortcut AUMID, or None if no AUMID has been provided.
    pub fn get_manifest_shortcut_aumid(&self) -> Option<String> {
        if self.manifest.shortcut_aumid.is_empty() {
            return None;
        }
        Some(self.manifest.shortcut_aumid.clone())
    }

    /// Returns the release notes (markdown) of the current app, as provided to `vpk pack --releaseNotes`.
    /// Returns None if the release was packed without release notes.
    pub fn get_manifest_release_notes(&self) -> Option<String> {
        non_empty_trimmed(&self.manifest.release_notes)
    }

    /// Returns the release notes (rendered HTML) of the current app, as provided to `vpk pack --releaseNotes`.
    /// Returns None if the release was packed without release notes.
    pub fn get_manifest_release_notes_html(&self) -> Option<String> {
        non_empty_trimmed(&self.manifest.release_notes_html)
    }

    /// Returns the Application User Model ID for this app.
    /// If a custom AUMID was specified during packaging, it will be returned.
    /// Otherwise, falls back to "velopack.{AppId}".
    pub fn get_app_user_model_id(&self) -> String {
        self.get_manifest_shortcut_aumid()
            .unwrap_or_else(|| format!("velopack.{}", self.manifest.id))
    }

    /// Returns a copy of the current VelopackLocator with the manifest field set to the given manifest.
    pub fn clone_self_with_new_manifest(&self, manifest: &Manifest) -> VelopackLocator {
        VelopackLocator {
            paths: self.paths.clone(),
            manifest: manifest.clone(),
        }
    }

    /// Returns whether the app is portable or installed.
    pub fn get_is_portable(&self) -> bool {
        self.paths.IsPortable
    }

    /// Returns whether the app was installed via MSI (indicated by a `.msi-installed` marker file).
    #[cfg(windows)]
    pub fn get_is_msi_install(&self) -> bool {
        self.paths.RootAppDir.join(".msi-installed").exists()
    }

    /// Attemps to open / lock a file in the app's package directory for exclusive write access.
    /// Fails immediately if the lock cannot be acquired.
    pub fn try_get_exclusive_lock(&self) -> Result<LockFile, Error> {
        info!("Attempting to acquire exclusive lock on packages directory (non-blocking)...");
        let packages_dir = self.get_packages_dir();
        std::fs::create_dir_all(&packages_dir)?;
        let lock_file_path = packages_dir.join(".velopack_lock");
        let lock_file = LockFile::try_acquire_lock(&lock_file_path)?;
        Ok(lock_file)
    }

    fn get_or_create_staged_user_id(&self) -> String {
        let packages_dir = self.get_packages_dir();
        let beta_id_path = packages_dir.join(".betaId");
        if beta_id_path.exists() {
            info!("Found existing staged user id...");
            if let Ok(beta_id) = std::fs::read_to_string(&beta_id_path) {
                return beta_id;
            }
        }
        let new_id = Uuid::new_v4();
        if let Err(_e) = std::fs::write(&beta_id_path, new_id.to_string()) {
            warn!("Couldn't write out staging userId.");
        } else {
            info!("Generated new staging userId: {}", new_id);
        }
        new_id.to_string()
    }
}

/// Create a paths object containing default / ideal paths for a given root directory
/// Generally, this should not be used except for installing the app for the first time.
#[cfg(target_os = "windows")]
pub fn create_config_from_root_dir<P: AsRef<std::path::Path>>(root_dir: P) -> VelopackLocatorConfig {
    let root_dir = root_dir.as_ref();
    VelopackLocatorConfig {
        RootAppDir: root_dir.to_path_buf(),
        UpdateExePath: root_dir.join("Update.exe"),
        PackagesDir: root_dir.join("packages"),
        ManifestPath: root_dir.join("current").join(VERSION_FILE_NAME),
        CurrentBinaryDir: root_dir.join("current"),
        IsPortable: root_dir.join(".portable").exists(),
    }
}

/// LocationContext is an enumeration of possible contexts for locating the current app manifest.
#[derive(Debug, Clone)]
pub enum LocationContext {
    /// Should not really be used, will try a few other enumerations to locate the app manifest.
    Unknown,
    /// Locates the app manifest by assuming the current process is Update.exe.
    IAmUpdateExe,
    /// Locates the app manifest by assuming the current process is inside the application current/binary directory.
    FromCurrentExe,
    /// Locates the app manifest by assuming the app is installed in the specified root directory,
    /// with an optional packages directory override.
    FromSpecifiedRootDir(PathBuf, Option<PathBuf>),
    /// Locates the app manifest by assuming the specified path is inside the application current/binary directory.
    FromSpecifiedAppExecutable(PathBuf),
}

/// Automatically locates the current app's important paths. If the app is not installed, it will return an error.
#[cfg(target_os = "windows")]
pub fn auto_locate_app_manifest(context: LocationContext) -> Result<VelopackLocator, Error> {
    info!("Auto-locating app manifest...");
    match context {
        LocationContext::Unknown => {
            warn!("Unknown location context, trying to auto-locate from current exe location...");
            if let Ok(locator) = auto_locate_app_manifest(LocationContext::FromCurrentExe) {
                return Ok(locator);
            }
            if let Ok(locator) = auto_locate_app_manifest(LocationContext::IAmUpdateExe) {
                return Ok(locator);
            }
        }
        LocationContext::FromCurrentExe => {
            let current_exe = std::env::current_exe()?;
            return auto_locate_app_manifest(LocationContext::FromSpecifiedAppExecutable(current_exe));
        }
        LocationContext::FromSpecifiedRootDir(root_dir, package_dir) => {
            let mut config = create_config_from_root_dir(&root_dir);
            if let Some(pkg_dir) = package_dir {
                config.PackagesDir = pkg_dir;
            }
            let locator = VelopackLocator::new(&config)?;
            return Ok(locator);
        }
        LocationContext::FromSpecifiedAppExecutable(exe_path) => {
            // check if Update.exe exists in parent dir, if it does, that's the root dir.
            if let Some(parent_dir) = exe_path.parent() {
                if parent_dir.join("Update.exe").exists() {
                    info!("Found Update.exe in parent directory: {}", parent_dir.to_string_lossy());
                    let config = create_config_from_root_dir(parent_dir);
                    let locator = VelopackLocator::new(&config)?;
                    return Ok(locator);
                }
            }

            // see if we can find the current dir in the current path, if we're more nested than that.
            let path = exe_path.to_string_lossy();
            let idx = path.rfind("\\current\\");
            if let Some(i) = idx {
                let maybe_root = &path[..i];
                let maybe_root = PathBuf::from(maybe_root);
                if maybe_root.join("Update.exe").exists() {
                    info!(
                        "Found Update.exe by current path pattern search in directory: {}",
                        maybe_root.to_string_lossy()
                    );
                    let config = create_config_from_root_dir(&maybe_root);
                    let locator = VelopackLocator::new(&config)?;
                    return Ok(locator);
                }
            }
        }
        LocationContext::IAmUpdateExe => {
            let exe_path = std::env::current_exe()?;
            if let Some(parent_dir) = exe_path.parent() {
                let config = create_config_from_root_dir(parent_dir);
                let locator = VelopackLocator::new(&config)?;
                return Ok(locator);
            }
        }
    };

    Err(Error::NotInstalled("Could not auto-locate app manifest".to_owned()))
}

#[cfg(target_os = "linux")]
/// Automatically locates the current app's important paths. If the app is not installed, it will return an error.
pub fn auto_locate_app_manifest(context: LocationContext) -> Result<VelopackLocator, Error> {
    let mut search_path = std::env::current_exe()?;
    let mut package_dir_override: Option<PathBuf> = None;
    let mut appimage_path_override: Option<PathBuf> = None;
    match context {
        LocationContext::FromSpecifiedRootDir(dir, pkg_dir) => {
            if dir.is_file() {
                // Newer libraries pass the AppImage file path directly.
                appimage_path_override = Some(dir);
            }
            // If dir is a directory (older libraries pass the mounted root),
            // ignore it — we derive paths from current_exe() and $APPIMAGE instead.
            package_dir_override = pkg_dir;
        }
        LocationContext::FromSpecifiedAppExecutable(exe) => search_path = exe,
        _ => {}
    }

    let search_string = search_path.to_string_lossy();
    let idx = search_string.find("/usr/bin/");
    if idx.is_none() {
        return Err(Error::NotInstalled(format!(
            "Could not locate '/usr/bin/' in executable path {}",
            search_string
        )));
    }
    let idx = idx.unwrap();
    let mount_dir = PathBuf::from(search_string[..idx].to_string());
    let contents_dir = mount_dir.join("usr").join("bin");
    let update_exe_path = contents_dir.join("UpdateNix");
    let metadata_path = contents_dir.join(VERSION_FILE_NAME);

    if !update_exe_path.exists() {
        return Err(Error::NotInstalled(format!(
            "UpdateNix does not exist at the expected path: {}",
            update_exe_path.to_string_lossy()
        )));
    }

    let appimage_from_env = std::env::var("APPIMAGE")
        .ok()
        .filter(|v| !v.is_empty() && PathBuf::from(v).exists())
        .map(PathBuf::from);

    let appimage_path = if let Some(p) = appimage_path_override {
        if p.exists() {
            p
        } else if let Some(fallback) = appimage_from_env.clone() {
            error!(
                "Specified AppImage path '{}' does not exist, falling back to $APPIMAGE='{}'",
                p.to_string_lossy(),
                fallback.to_string_lossy()
            );
            fallback
        } else {
            return Err(Error::NotInstalled(format!(
                "The specified AppImage path does not exist: {}",
                p.to_string_lossy()
            )));
        }
    } else if let Some(p) = appimage_from_env {
        p
    } else {
        let env_val = std::env::var("APPIMAGE").unwrap_or_default();
        return Err(Error::NotInstalled(if env_val.is_empty() {
            "The $APPIMAGE environment variable is not set. Is this app running as an AppImage?".to_string()
        } else {
            format!("The $APPIMAGE environment variable points to a path that does not exist: {}", env_val)
        }));
    };
    info!("Resolved AppImage path: {}", appimage_path.to_string_lossy());

    let app = read_current_manifest(&metadata_path)?;
    let packages_dir = if let Some(pkg_dir) = package_dir_override {
        pkg_dir
    } else {
        PathBuf::from("/var/tmp/velopack").join(&app.id).join("packages")
    };

    let config = VelopackLocatorConfig {
        RootAppDir: appimage_path,
        UpdateExePath: update_exe_path,
        PackagesDir: packages_dir,
        ManifestPath: metadata_path,
        CurrentBinaryDir: contents_dir,
        IsPortable: true,
    };

    Ok(VelopackLocator::new_with_manifest(config, app))
}

#[cfg(target_os = "macos")]
/// Automatically locates the current app's important paths. If the app is not installed, it will return an error.
pub fn auto_locate_app_manifest(context: LocationContext) -> Result<VelopackLocator, Error> {
    let mut search_path = std::env::current_exe()?;
    let mut package_dir_override: Option<PathBuf> = None;
    match context {
        LocationContext::FromSpecifiedRootDir(dir, pkg_dir) => {
            search_path = dir.join("dummy");
            package_dir_override = pkg_dir;
        }
        LocationContext::FromSpecifiedAppExecutable(exe) => search_path = exe,
        _ => {}
    }

    let search_string = search_path.to_string_lossy();
    let idx = search_string.find(".app/");
    if idx.is_none() {
        return Err(Error::NotInstalled(format!(
            "Could not locate '.app' in executable path {}",
            search_string
        )));
    }
    let idx = idx.unwrap();
    let path = search_string[..(idx + 4)].to_string();

    let root_app_dir = PathBuf::from(&path);
    let contents_dir = root_app_dir.join("Contents").join("MacOS");
    let update_exe_path = contents_dir.join("UpdateMac");
    let metadata_path = contents_dir.join(VERSION_FILE_NAME);
    let resources_metadata_path = root_app_dir.join("Contents").join("Resources").join(VERSION_FILE_NAME);

    if !update_exe_path.exists() {
        return Err(Error::NotInstalled("UpdateMac does not exist in the expected path".to_owned()));
    }

    let (app, resolved_metadata_path) = read_current_manifest(&metadata_path)
        .map(|m| (m, metadata_path))
        .or_else(|_| read_current_manifest(&resources_metadata_path).map(|m| (m, resources_metadata_path)))?;

    let packages_dir = if let Some(pkg_dir) = package_dir_override {
        pkg_dir
    } else {
        #[allow(deprecated)]
        let mut dir = std::env::home_dir().expect("Could not locate user home directory via $HOME or /etc/passwd");
        dir.push("Library");
        dir.push("Caches");
        dir.push("velopack");
        dir.push(&app.id);
        dir.push("packages");
        dir
    };

    let config = VelopackLocatorConfig {
        RootAppDir: root_app_dir,
        UpdateExePath: update_exe_path,
        PackagesDir: packages_dir,
        ManifestPath: resolved_metadata_path,
        CurrentBinaryDir: contents_dir,
        IsPortable: true,
    };

    Ok(VelopackLocator::new_with_manifest(config, app))
}

fn read_current_manifest(nuspec_path: &Path) -> Result<Manifest, Error> {
    if nuspec_path.exists() {
        if let Ok(nuspec) = misc::retry_io(|| std::fs::read_to_string(nuspec_path)) {
            return bundle::read_manifest_from_string(&nuspec);
        }
    }
    Err(Error::NotInstalled(format!(
        "Manifest file does not exist or is not readable: {:?}",
        nuspec_path
    )))
}

/// Extension of a staged update folder in the packages directory: `<Name>-full.staged` for `<Name>-full.nupkg`.
pub const STAGED_EXTENSION: &str = "staged";
/// Extension of a download or staged folder that is still being written.
pub const PARTIAL_EXTENSION: &str = "partial";
/// Folder of a staged update holding the new `current` contents.
pub const STAGED_APP_DIR: &str = "app";
/// Folder of a staged update holding files for the install root.
pub const STAGED_ROOT_DIR: &str = "root";

/// The staged update folder that stands in for the full package at `package_path`.
pub fn staged_update_dir(package_path: &Path) -> PathBuf {
    package_path.with_extension(STAGED_EXTENSION)
}

/// Where a pending update came from.
#[derive(Debug, Clone, Copy, PartialEq, Eq)]
pub enum LocalUpdateKind {
    /// A full package, applied by extracting it.
    Package,
    /// A staged update folder, applied by renaming its `app` folder into place.
    Staged,
}

/// A full package or staged update folder in the packages directory.
#[derive(Debug, Clone)]
pub struct LocalUpdate {
    /// Path of the package file or staged folder.
    pub path: PathBuf,
    /// The version manifest of the update.
    pub manifest: Manifest,
    /// Whether `path` is a package or a staged folder.
    pub kind: LocalUpdateKind,
}

impl LocalUpdate {
    /// The full package file name this update stands for: a staged folder's name with `.nupkg` in place of `.staged`.
    pub fn package_file_name(&self) -> String {
        let name = match self.kind {
            LocalUpdateKind::Package => self.path.file_name(),
            LocalUpdateKind::Staged => self.path.file_stem(),
        };
        let name = name.map(|n| n.to_string_lossy().to_string()).unwrap_or_default();
        match self.kind {
            LocalUpdateKind::Package => name,
            LocalUpdateKind::Staged => format!("{}.nupkg", name),
        }
    }
}

/// Where the version manifest sits in an app folder laid out as a package's `lib/app/`: inside `Contents/Resources` of a
/// macOS .app, at the top elsewhere.
pub fn app_version_file(app_dir: &Path) -> PathBuf {
    #[cfg(target_os = "macos")]
    {
        app_dir.join("Contents").join("Resources").join(VERSION_FILE_NAME)
    }
    #[cfg(not(target_os = "macos"))]
    {
        app_dir.join(VERSION_FILE_NAME)
    }
}

/// Reads the version manifest of a staged update folder.
pub fn read_staged_manifest(staged_dir: &Path) -> Result<Manifest, Error> {
    read_current_manifest(&app_version_file(&staged_dir.join(STAGED_APP_DIR)))
}

/// Returns every readable full package (`*-full.nupkg`) and staged update folder (`*.staged`) in the given
/// directory. Unreadable packages, staged folders without a readable version manifest and partial downloads are left out.
pub fn find_local_updates(packages_dir: &Path) -> Vec<LocalUpdate> {
    info!("Searching for local updates in: {:?}", packages_dir);
    let mut results = Vec::new();
    let entries = match std::fs::read_dir(packages_dir) {
        Ok(entries) => entries,
        Err(e) => {
            debug!("Unable to read packages directory {:?}: {}", packages_dir, e);
            return results;
        }
    };
    for entry in entries.flatten() {
        let path = entry.path();
        let name = entry.file_name().to_string_lossy().to_ascii_lowercase();
        let is_dir = entry.file_type().map(|t| t.is_dir()).unwrap_or(false);
        let found = if is_dir && name.ends_with(&format!(".{}", STAGED_EXTENSION)) {
            match read_staged_manifest(&path) {
                Ok(manifest) => Some((manifest, LocalUpdateKind::Staged)),
                Err(e) => {
                    warn!("Ignoring staged update {:?}: {}", path, e);
                    None
                }
            }
        } else if !is_dir && name.ends_with("-full.nupkg") {
            bundle::load_bundle_from_file(&path)
                .and_then(|mut b| b.read_manifest())
                .ok()
                .map(|m| (m, LocalUpdateKind::Package))
        } else {
            None
        };
        if let Some((manifest, kind)) = found {
            info!("Found {} ({:?}): '{:?}'", manifest.version, kind, path);
            results.push(LocalUpdate { path, manifest, kind });
        }
    }
    results
}

/// Orders updates by version, a staged folder above a package of the same version.
fn local_update_order(a: &LocalUpdate, b: &LocalUpdate) -> std::cmp::Ordering {
    a.manifest
        .version
        .cmp(&b.manifest.version)
        .then_with(|| (a.kind == LocalUpdateKind::Staged).cmp(&(b.kind == LocalUpdateKind::Staged)))
}

/// Returns the highest version among the given updates; a staged folder wins a tie with a package.
pub fn latest_local_update(updates: &[LocalUpdate]) -> Option<&LocalUpdate> {
    updates.iter().max_by(|a, b| local_update_order(a, b))
}

/// Returns the newest full package or staged update folder in the given directory.
pub fn find_latest_local_update(packages_dir: &Path) -> Option<LocalUpdate> {
    latest_local_update(&find_local_updates(packages_dir)).cloned()
}

/// Trims `value` and returns it, or None if nothing but whitespace remains. The nuspec writer wraps
/// release notes in a CDATA section padded with newlines, so the raw manifest text is never clean.
fn non_empty_trimmed(value: &str) -> Option<String> {
    let trimmed = value.trim();
    if trimmed.is_empty() {
        None
    } else {
        Some(trimmed.to_string())
    }
}

#[cfg(test)]
pub(crate) mod test_support {
    use std::io::Write;
    use std::path::{Path, PathBuf};

    pub fn test_nuspec(id: &str, version: &str) -> String {
        format!(
            r#"<?xml version="1.0" encoding="utf-8"?>
<package xmlns="http://schemas.microsoft.com/packaging/2010/07/nuspec.xsd">
  <metadata>
    <id>{id}</id>
    <version>{version}</version>
    <title>{id}</title>
    <authors>test</authors>
    <description>test</description>
    <mainExe>test.exe</mainExe>
  </metadata>
</package>"#
        )
    }

    /// Writes a minimal `<id>-<version>-full.nupkg` (a zip holding only a nuspec).
    pub fn write_test_nupkg(dir: &Path, id: &str, version: &str) -> PathBuf {
        let path = dir.join(format!("{}-{}-full.nupkg", id, version));
        let mut zip = zip::ZipWriter::new(std::fs::File::create(&path).unwrap());
        zip.start_file(format!("{}.nuspec", id), zip::write::SimpleFileOptions::default())
            .unwrap();
        zip.write_all(test_nuspec(id, version).as_bytes()).unwrap();
        zip.finish().unwrap();
        path
    }

    /// Writes a minimal `<id>-<version>-full.staged` folder holding `app/pkg.version`.
    pub fn write_test_staged(dir: &Path, id: &str, version: &str) -> PathBuf {
        let path = dir.join(format!("{}-{}-full.staged", id, version));
        let app = path.join(super::STAGED_APP_DIR);
        std::fs::create_dir_all(&app).unwrap();
        let version_file = super::app_version_file(&app);
        std::fs::create_dir_all(version_file.parent().unwrap()).unwrap();
        std::fs::write(version_file, test_nuspec(id, version)).unwrap();
        path
    }
}

#[test]
fn test_find_latest_local_update_prefers_higher_version_then_staged() {
    use test_support::*;
    let tmp_dir = tempfile::TempDir::new().unwrap();
    let dir = tmp_dir.path();

    let pkg_2 = write_test_nupkg(dir, "TestApp", "2.0.0");
    let staged_1 = write_test_staged(dir, "TestApp", "1.0.0");
    let latest = find_latest_local_update(dir).unwrap();
    assert_eq!(latest.path, pkg_2);
    assert_eq!(latest.kind, LocalUpdateKind::Package);
    assert_eq!(latest.package_file_name(), "TestApp-2.0.0-full.nupkg");

    let staged_3 = write_test_staged(dir, "TestApp", "3.0.0");
    let latest = find_latest_local_update(dir).unwrap();
    assert_eq!(latest.path, staged_3);
    assert_eq!(latest.kind, LocalUpdateKind::Staged);
    assert_eq!(latest.manifest.version, Version::new(3, 0, 0));
    assert_eq!(latest.package_file_name(), "TestApp-3.0.0-full.nupkg");

    // a tie goes to the staged folder, whichever is found first
    let pkg_3 = write_test_nupkg(dir, "TestApp", "3.0.0");
    assert_eq!(find_latest_local_update(dir).unwrap().path, staged_3);
    std::fs::remove_dir_all(&staged_3).unwrap();
    assert_eq!(find_latest_local_update(dir).unwrap().path, pkg_3);
    assert_eq!(find_local_updates(dir).len(), 3);
    assert!(staged_1.is_dir());
}

#[test]
fn test_find_local_updates_ignores_partial_and_garbage() {
    use test_support::*;
    let tmp_dir = tempfile::TempDir::new().unwrap();
    let dir = tmp_dir.path();

    // a staged folder still being built
    let partial = write_test_staged(dir, "TestApp", "5.0.0");
    std::fs::rename(&partial, dir.join("TestApp-5.0.0-full.staged.partial")).unwrap();
    // a partial download
    std::fs::write(dir.join("TestApp-6.0.0-full.partial"), b"abc").unwrap();
    // a staged folder with no version manifest, and one whose manifest does not parse
    std::fs::create_dir_all(dir.join("TestApp-7.0.0-full.staged").join("app")).unwrap();
    let bad = write_test_staged(dir, "TestApp", "8.0.0");
    std::fs::write(app_version_file(&bad.join("app")), b"<package/>").unwrap();
    // a file named like a staged folder
    std::fs::write(dir.join("TestApp-9.0.0-full.staged"), b"abc").unwrap();
    // a delta package
    std::fs::copy(write_test_nupkg(dir, "TestApp", "10.0.0"), dir.join("TestApp-10.0.0-delta.nupkg")).unwrap();
    std::fs::remove_file(dir.join("TestApp-10.0.0-full.nupkg")).unwrap();

    assert!(find_local_updates(dir).is_empty());
    assert!(find_latest_local_update(dir).is_none());

    let pkg = write_test_nupkg(dir, "TestApp", "1.0.0");
    assert_eq!(find_latest_local_update(dir).unwrap().path, pkg);
    assert!(find_latest_local_update(&dir.join("missing")).is_none());
}

#[test]
fn test_staged_update_dir_replaces_the_package_extension() {
    assert_eq!(
        staged_update_dir(Path::new("C:/pkgs/App-1.2.3-full.nupkg")),
        PathBuf::from("C:/pkgs/App-1.2.3-full.staged")
    );
}

#[test]
fn test_locator_staged_id_for_new_user() {
    //Create new locator with paths to a test directory
    let tmp_dir = tempfile::TempDir::new().unwrap();
    let tmp_buf = tmp_dir.path().to_path_buf();
    let test_dir = tmp_buf.join(format!("velopack_{}", misc::random_string(8)));

    let mut paths = VelopackLocatorConfig::default();
    paths.PackagesDir = test_dir;
    //Esure the packages directory exists
    assert!(std::fs::create_dir_all(&paths.PackagesDir).is_ok());

    let locator = VelopackLocator::new_with_manifest(paths, Manifest::default());

    let staged_user_id = locator.get_staged_user_id();

    assert_ne!(staged_user_id, "");
    let packages_dir = locator.get_packages_dir();
    let beta_id_path = packages_dir.join(".betaId");
    assert!(beta_id_path.exists());

    if let Ok(beta_id) = std::fs::read_to_string(&beta_id_path) {
        assert_eq!(staged_user_id, beta_id);
    } else {
        assert!(false, "Couldn't read staging userId.");
    }
}

#[test]
fn test_locator_staged_id_for_existing_user() {
    let tmp_dir = tempfile::TempDir::new().unwrap();
    let tmp_buf = tmp_dir.path().to_path_buf();
    let test_dir = tmp_buf.join(format!("velopack_{}", misc::random_string(8)));

    let mut paths = VelopackLocatorConfig::default();
    paths.PackagesDir = test_dir;
    //Esure the packages directory exists
    assert!(std::fs::create_dir_all(&paths.PackagesDir).is_ok());

    let locator = VelopackLocator::new_with_manifest(paths, Manifest::default());

    let packages_dir = locator.get_packages_dir();
    let beta_id_path = packages_dir.join(".betaId");

    let expected_user_id = "test user id";
    std::fs::write(&beta_id_path, expected_user_id).unwrap();

    let staged_user_id = locator.get_staged_user_id();

    assert_eq!(expected_user_id, staged_user_id);
}

#[test]
fn test_locator_release_notes_are_trimmed_and_none_when_absent() {
    let locator = VelopackLocator::new_with_manifest(VelopackLocatorConfig::default(), Manifest::default());
    assert_eq!(locator.get_manifest_release_notes(), None);
    assert_eq!(locator.get_manifest_release_notes_html(), None);

    let mut manifest = Manifest::default();
    manifest.release_notes = "\n# Notes\n\n- one\n".to_string();
    manifest.release_notes_html = "   ".to_string();
    let locator = VelopackLocator::new_with_manifest(VelopackLocatorConfig::default(), manifest);
    assert_eq!(locator.get_manifest_release_notes().as_deref(), Some("# Notes\n\n- one"));
    assert_eq!(locator.get_manifest_release_notes_html(), None);
}
