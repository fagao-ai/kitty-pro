//! In-app update check against the project's GitHub Releases.
//!
//! The design follows what Magpie's `UpdateService` gets right and stops where
//! that design stops working for us:
//!
//! - One small JSON document describes the newest release, fetched from a
//!   fixed, non-user-supplied URL, compared against the running build, and
//!   reported through an explicit status enum.
//! - Automatic checks are throttled to once a day, remembered across restarts,
//!   and can be switched off.
//! - Anything the check cannot classify - a malformed tag, an asset with no
//!   operating system in its name, an architecture with no published build - is
//!   reported as "nothing to install", never as an invitation to fetch a binary
//!   that cannot run.
//!
//! The check and the install answer different questions. The check reads
//! GitHub's release API and always ends at "here is the release"; whether that
//! release can be installed in place is decided by the package shipped next to
//! this executable ([`nsh_updater`]). A packaged desktop app with an
//! `nsh-updater.json` downloads the manifest's archive, verifies its size and
//! SHA-256, replaces itself and restarts. An installation that predates that
//! file - or runs where its directory is not writable - gets the release link
//! instead. Android downloads the release's APK, checks it the same way, and
//! hands it to the system package installer, which owns the upgrade. The browser
//! keeps the link: a page cannot replace the server that serves it.
//!
//! Requests go out from the app process, never from a browser, so a page served
//! over LAN cannot be pointed at a third-party host by anything in a profile.

use super::{api_err, ApiError, ApiErrorCode};
use proxy_core::{select_asset, GitHubRelease, ReleaseTarget};
use serde::{Deserialize, Serialize};
#[cfg(any(target_os = "android", target_os = "windows", test))]
mod installer_cache;
// Only the throttle reads this, and the throttle exists only where a check can
// reach GitHub: importing it unconditionally warns on the `wasm32` client.
#[cfg(any(
    target_os = "android",
    target_os = "macos",
    target_os = "windows",
    target_os = "linux"
))]
use nsh_updater::{Available, Config, Download};
#[cfg(not(target_arch = "wasm32"))]
use proxy_core::UPDATE_CHECK_INTERVAL_SECS;

/// Repository whose releases this build checks, overridable for forks at compile
/// time so a fork never prompts its users to install someone else's binaries:
/// `KITTY_UPDATE_REPO=acme/kitty-pro cargo build`.
///
/// Only the native side reaches GitHub, so a browser build carries the constant
/// without reading it.
#[allow(dead_code)]
const UPDATE_REPO: &str = match option_env!("KITTY_UPDATE_REPO") {
    Some(repo) => repo,
    None => "fagao-ai/kitty-pro",
};

/// The GitHub Releases API payload is small; the cap only exists so a hostile or
/// misconfigured redirect cannot make the app allocate freely.
#[cfg(not(target_arch = "wasm32"))]
const MAX_RELEASE_BYTES: usize = 1024 * 1024;

/// An update manifest is small; the cap keeps a hostile redirect from making
/// the app allocate freely.
#[cfg(any(
    target_os = "android",
    target_os = "macos",
    target_os = "windows",
    target_os = "linux"
))]
const MAX_UPDATE_MANIFEST_BYTES: usize = 256 * 1024;

/// The largest archive this app will download. `nsh update-manifest` records the
/// exact size, and [`Download`] enforces it; this is the fallback for a manifest
/// that omits it.
#[cfg(any(
    target_os = "android",
    target_os = "macos",
    target_os = "windows",
    target_os = "linux"
))]
const MAX_UPDATE_ARCHIVE_BYTES: u64 = 1024 * 1024 * 1024;

/// Settings the update card shows and edits.
#[derive(Debug, Clone, PartialEq, Eq, Serialize, Deserialize)]
pub struct UpdateSettings {
    /// Contact GitHub at startup and once a day to look for a newer release.
    #[serde(default = "default_auto_check")]
    pub auto_check: bool,
    /// Unix seconds of the last check that reached GitHub, kept across restarts.
    #[serde(default)]
    pub last_check_at: u64,
}

impl Default for UpdateSettings {
    fn default() -> Self {
        Self {
            auto_check: default_auto_check(),
            last_check_at: 0,
        }
    }
}

const fn default_auto_check() -> bool {
    true
}

/// Which half of the check a status is reporting.
#[derive(Debug, Clone, Copy, Default, PartialEq, Eq, Serialize, Deserialize)]
#[serde(rename_all = "snake_case")]
pub enum AppUpdateState {
    /// Nothing has been asked yet.
    #[default]
    Idle,
    /// The running shell has no publishable package to update from.
    Unsupported,
    /// The newest published release is not newer than this build.
    UpToDate,
    /// A newer release exists.
    Available,
    /// The last check failed.
    Failed,
}

/// Which updater path an app installation uses.
///
/// Most packaged desktop builds hand the verified archive to `nsh-updater`.
/// A Windows MSI, however, owns the registry components and shortcut in
/// `Program Files`; replacing those files behind the installer would leave
/// Windows' own package record and the installed version out of step. Such an
/// install therefore downloads and launches its signed MSI. Android is the same
/// shape: the system package manager owns an app's installation, so the verified
/// APK is handed to it rather than swapped in behind its back.
#[derive(Debug, Clone, Copy, PartialEq, Eq, Serialize, Deserialize)]
#[serde(rename_all = "snake_case")]
pub enum AppUpdateMechanism {
    /// Replace the portable directory or app bundle in place.
    Archive,
    /// Download the package installer (a Windows MSI or an Android APK) and run it.
    Package,
}

/// One release, reduced to what the card renders.
#[derive(Debug, Clone, PartialEq, Eq, Serialize, Deserialize)]
pub struct AppRelease {
    /// Version with the leading `v` removed, ready to compare. The card renders
    /// it as `v1.2.3`, which is how the tag reads on GitHub.
    pub version: String,
    /// Release title, falling back to the version.
    pub title: String,
    /// Release page. The card links here rather than straight to an asset, so the
    /// notes and the checksums are one click away from the download.
    pub url: String,
    #[serde(default)]
    pub notes: Option<String>,
    #[serde(default)]
    pub published_at: Option<String>,
    #[serde(default)]
    pub prerelease: bool,
    /// Installer this installation should take, `None` when the release publishes
    /// nothing for this operating system and CPU.
    #[serde(default)]
    pub asset: Option<String>,
    #[serde(default)]
    pub asset_size: u64,
}

/// Everything the update card needs, in one read.
#[derive(Debug, Clone, PartialEq, Eq, Serialize, Deserialize)]
pub struct AppUpdateStatus {
    pub state: AppUpdateState,
    pub current_version: String,
    /// Newest release GitHub reported, whether or not it is newer than this build.
    #[serde(default)]
    pub latest: Option<AppRelease>,
    pub last_check_at: u64,
    /// The newest release is the one the user chose to ignore. The card stays
    /// readable but stops presenting the update as something to act on.
    #[serde(default)]
    pub snoozed: bool,
    /// `<kind> · <os> · <arch>` the asset matcher was asked for. Shown so "no
    /// package for you" is at least a specific answer.
    pub target: String,
    #[serde(default)]
    pub error: Option<String>,
    /// Whether this installation can replace itself in place: a packaged desktop
    /// app carrying both `nsh-updater.json` and `app.json`, in a directory the
    /// user can write.
    #[serde(default)]
    pub can_install: bool,
    /// Which installer path `can_install` promises. Absent on older wire data,
    /// unsupported targets and when no in-app install is available.
    #[serde(default)]
    pub mechanism: Option<AppUpdateMechanism>,
    /// Unix seconds on the machine that produced this answer.
    ///
    /// Ages are rendered from this rather than from the reader's own clock: a
    /// browser client compiled to `wasm32` has no platform clock at all (reading
    /// one traps), and the machine that checked GitHub is the only one whose
    /// "three hours ago" is worth showing.
    #[serde(default)]
    pub server_time: u64,
}

/// What a press on 下载并安装 did.
#[derive(Debug, Clone, PartialEq, Eq, Serialize, Deserialize)]
#[serde(rename_all = "snake_case")]
pub enum AppUpdateInstall {
    /// The new app is in place; the caller restarts into it.
    Archive { version: String },
    /// A downloaded package installer is ready; the caller launches it and quits.
    Package(AppUpdatePackageInstall),
    /// This installation cannot replace itself. `url` is where the user can get
    /// the release by hand, and `reason` says why.
    Manual {
        version: Option<String>,
        url: String,
        reason: String,
    },
    /// The update manifest has nothing newer than the running build.
    UpToDate,
}

/// Arguments of an installer-owned update.
#[derive(Debug, Clone, PartialEq, Eq, Serialize, Deserialize)]
pub struct AppUpdatePackageInstall {
    /// The version the installer carries.
    pub version: String,
    /// Absolute path of the downloaded installer.
    pub installer_path: String,
}

/// Arguments of [`check_app_update`].
#[derive(Debug, Clone, PartialEq, Eq, Serialize, Deserialize)]
pub struct AppUpdateRequest {
    /// The platform string the shell renders, so the check and the UI agree.
    pub platform: String,
    /// `CARGO_PKG_VERSION` of the shell being replaced.
    pub current_version: String,
    /// Ignore the daily throttle: the user pressed the button.
    pub force: bool,
}

/// Version of the browser page currently deployed beside the web server.
#[derive(Debug, Clone, PartialEq, Eq, Serialize, Deserialize)]
pub struct WebPageVersion {
    pub version: String,
}

pub async fn load_update_settings() -> Result<UpdateSettings, ApiError> {
    #[cfg(not(target_arch = "wasm32"))]
    {
        super::run_native_blocking("读取更新设置失败", || {
            #[cfg(any(target_os = "android", target_os = "windows"))]
            if let Ok(directory) = installer_directory() {
                installer_cache::prune(&directory, None, std::time::SystemTime::now());
            }
            read_state().map(|state| state.settings)
        })
        .await
    }
    #[cfg(target_arch = "wasm32")]
    {
        // A browser has no state file of its own; the server it is talking to owns
        // the schedule, and the web shell shows the server's answer instead.
        Ok(UpdateSettings::default())
    }
}

pub async fn save_update_settings(settings: UpdateSettings) -> Result<UpdateSettings, ApiError> {
    #[cfg(not(target_arch = "wasm32"))]
    {
        let _guard = state_lock().lock().await;
        let mut state = super::run_native_blocking("读取更新状态失败", read_state).await?;
        // Only the switch belongs to the caller. The throttle timestamp stays
        // whatever the last real check wrote, so a client cannot reset the daily
        // window by posting a stale settings object.
        state.settings.auto_check = settings.auto_check;
        let saved = state.clone();
        super::run_native_blocking("保存更新设置失败", move || write_state(&saved)).await?;
        Ok(state.settings)
    }
    #[cfg(target_arch = "wasm32")]
    {
        let _ = settings;
        Err(api_err(ApiErrorCode::Internal, "浏览器端不能写入更新设置"))
    }
}

/// Look for a newer release.
///
/// `force: false` honours the daily throttle and answers from the last result
/// that reached GitHub, which is what makes a startup check free on every
/// subsequent launch. `force: true` is the button in the settings card.
pub async fn check_app_update(request: AppUpdateRequest) -> Result<AppUpdateStatus, ApiError> {
    #[cfg(not(target_arch = "wasm32"))]
    {
        let now = unix_now();
        // S12: the client-supplied version is untrusted. The server build's own
        // CARGO_PKG_VERSION is the authority for "what is currently installed".
        let current_version = env!("CARGO_PKG_VERSION").to_string();

        // A shell with no published package gets an answer without touching the
        // state file or the network.
        let Some(target) = ReleaseTarget::detect(&request.platform) else {
            return Ok(AppUpdateStatus {
                state: AppUpdateState::Unsupported,
                current_version,
                latest: None,
                last_check_at: 0,
                snoozed: false,
                target: request.platform,
                error: None,
                can_install: false,
                mechanism: None,
                server_time: now,
            });
        };

        // Held for the whole round trip so two browser clients of one web server
        // cannot both reach GitHub, or read a half-written state file.
        let _guard = state_lock().lock().await;
        let mut state = super::run_native_blocking("读取更新状态失败", read_state).await?;
        let due = request.force
            || (state.settings.auto_check && should_check(now, state.settings.last_check_at));

        // A failure is reported but not remembered: it says nothing about whether
        // a newer release exists, and a stale error line would outlive its cause.
        let mut error = None;
        if due {
            match fetch_release(&target).await {
                Ok(latest) => {
                    state.latest = latest;
                    // Only a check that reached GitHub moves the throttle, so an
                    // offline morning does not postpone the next attempt by a day.
                    state.settings.last_check_at = now;
                    // A state file that will not write is worth reporting, but not
                    // worth throwing the answer away: the next launch will just ask
                    // again, which is exactly what an unthrottled check does.
                    if let Err(failure) = super::run_native_blocking("保存更新状态失败", {
                        let state = state.clone();
                        move || write_state(&state)
                    })
                    .await
                    {
                        error = Some(failure.to_string());
                    }
                }
                Err(failure) => error = Some(failure.to_string()),
            }
        }
        Ok(status_for(&target, &current_version, &state, error))
    }
    #[cfg(target_arch = "wasm32")]
    {
        let _ = request;
        Err(api_err(ApiErrorCode::Internal, "浏览器端不能直接检查更新"))
    }
}

/// Download and install a newer release in place.
///
/// The check that fills the card reads GitHub's release API; this reads the
/// package's own `latest.json`, verifies the selected package's declared size and
/// SHA-256, and hands the file to `nsh-updater`'s installer, Windows' MSI handler
/// or Android's package installer. They answer different questions: the card can
/// name a release before its manifest exists, so a missing or older manifest is
/// reported rather than guessed at.
pub async fn install_app_update() -> Result<AppUpdateInstall, ApiError> {
    #[cfg(target_os = "android")]
    {
        install_apk_update().await
    }
    #[cfg(target_os = "windows")]
    {
        if windows_install_uses_package() {
            install_package_update().await
        } else {
            install_packaged_update().await
        }
    }
    #[cfg(any(target_os = "macos", target_os = "linux"))]
    {
        install_packaged_update().await
    }
    #[cfg(not(any(
        target_os = "android",
        target_os = "macos",
        target_os = "windows",
        target_os = "linux"
    )))]
    {
        Err(api_err(
            ApiErrorCode::Update,
            "此平台不能在应用内安装更新，请从发布页下载",
        ))
    }
}

#[cfg(any(target_os = "macos", target_os = "windows", target_os = "linux"))]
async fn install_packaged_update() -> Result<AppUpdateInstall, ApiError> {
    let Some((config, installation)) = update_installation() else {
        return Ok(AppUpdateInstall::Manual {
            version: None,
            url: github_release_page(UPDATE_REPO),
            reason: "当前安装没有应用内升级配置，请从发布页下载".to_owned(),
        });
    };

    let manifest = fetch_update_document(&config.manifest_url(), MAX_UPDATE_MANIFEST_BYTES).await?;
    let signature = match config.signature_url() {
        Some(url) => Some(fetch_update_document(&url, MAX_UPDATE_MANIFEST_BYTES).await?),
        None => None,
    };
    let available = config
        .check(&manifest, signature.as_deref(), &nsh_updater::platform())
        .map_err(|error| api_err(ApiErrorCode::Update, format!("更新清单不可用：{error}")))?;
    let Some(available) = available else {
        return Ok(AppUpdateInstall::UpToDate);
    };
    let Some(sha256) = available.sha256.clone() else {
        return Ok(AppUpdateInstall::Manual {
            version: Some(available.version),
            url: available.url,
            reason: "这个版本没有提供可直接安装的压缩包，请从发布页下载".to_owned(),
        });
    };
    if !installation.can_install() {
        let url = manual_release_url(&config, &available);
        return Ok(AppUpdateInstall::Manual {
            version: Some(available.version),
            url,
            reason: "应用所在目录不可写，请从发布页手动安装".to_owned(),
        });
    }

    let archive = download_update_archive(&available, &sha256).await?;
    let install_path = archive.clone();
    let installed = super::run_native_blocking("安装更新失败", move || {
        installation
            .install(&install_path)
            .map_err(|error| api_err(ApiErrorCode::Update, format!("安装更新失败：{error}")))
    })
    .await;
    let _ = std::fs::remove_file(&archive);
    installed?;
    Ok(AppUpdateInstall::Archive {
        version: available.version,
    })
}

/// Download the installer for an installation that owns package metadata.
///
/// This is the MSI path. A package's install directory is usually not writable
/// by the user, which is why the normal in-place probe would fall back to the
/// release page even though Windows can perform the upgrade safely. The MSI
/// itself upgrades the earlier package and removes stale files it owns.
#[cfg(target_os = "windows")]
async fn install_package_update() -> Result<AppUpdateInstall, ApiError> {
    let Some((config, _installation)) = update_installation() else {
        return Ok(AppUpdateInstall::Manual {
            version: None,
            url: github_release_page(UPDATE_REPO),
            reason: "当前安装没有应用内升级配置，请从发布页下载".to_owned(),
        });
    };

    let Some(available) = check_available_update(&config).await? else {
        return Ok(AppUpdateInstall::UpToDate);
    };
    if !available.url.ends_with(".msi") {
        return Ok(AppUpdateInstall::Manual {
            version: Some(available.version),
            url: available.url,
            reason: "更新清单没有提供 MSI 安装包，请从发布页下载".to_owned(),
        });
    }

    let archive = download_update_file(&available).await?;
    let installer_path = archive.display().to_string();
    Ok(AppUpdateInstall::Package(AppUpdatePackageInstall {
        version: available.version,
        installer_path,
    }))
}

/// Download the release's APK and hand it to Android's package installer.
///
/// The phone reuses `nsh-updater`'s manifest, signature and checksum half — the
/// same `latest.json` the desktop reads — but not its file-replacement installer,
/// which only the desktop targets compile. Android's package manager owns an
/// app's installation, so the verified APK is downloaded into the app's private
/// files directory and the system installer is asked to upgrade from it.
#[cfg(target_os = "android")]
async fn install_apk_update() -> Result<AppUpdateInstall, ApiError> {
    let config = match android_update_config() {
        Some(config) => config,
        None => {
            return Ok(AppUpdateInstall::Manual {
                version: None,
                url: github_release_page(UPDATE_REPO),
                reason: "当前安装没有应用内升级配置，请从发布页下载".to_owned(),
            });
        }
    };

    let Some(available) = check_available_update(&config).await? else {
        return Ok(AppUpdateInstall::UpToDate);
    };
    if !available.url.ends_with(".apk") {
        return Ok(AppUpdateInstall::Manual {
            version: Some(available.version),
            url: available.url,
            reason: "更新清单没有提供 APK 安装包，请从发布页下载".to_owned(),
        });
    }

    let archive = download_update_file(&available).await?;
    let installer_path = archive.display().to_string();
    Ok(AppUpdateInstall::Package(AppUpdatePackageInstall {
        version: available.version,
        installer_path,
    }))
}

/// Read the updater configuration `nsh package` wrote into the APK's assets.
///
/// Android has no `resources/nsh` directory on disk; the same asset tree is read
/// through the JVM (see `singbox::android::read_update_config`). A development
/// run, or an APK packaged before the app declared an updater, has no asset, and
/// that is a manual update rather than an error.
#[cfg(target_os = "android")]
fn android_update_config() -> Option<Config> {
    let bytes = singbox::android::read_update_config().ok()??;
    let config = Config::parse(&bytes).ok()?;
    // A coexist build carries the release APK's config but installs under
    // another package name. Offering to download that APK would install a
    // second app rather than upgrade this one, so treat it as unconfigurable
    // and leave the release page to the user.
    (singbox::android::package_name().ok()? == config.id).then_some(config)
}

/// Ask Android's package installer to open a downloaded APK.
///
/// Exposed through `api` so the interface crate never links the JNI bridge
/// directly; returns the Kotlin bridge's status (`installed`, `settings` or
/// `error: …`) for the caller to report.
#[cfg(target_os = "android")]
pub fn launch_apk_installer(path: &str) -> Result<String, ApiError> {
    singbox::android::launch_apk_installer(path)
        .map_err(|error| api_err(ApiErrorCode::Update, error.to_string()))
}

/// Fetch the release manifest and decide whether it offers this machine a newer
/// version, verifying its signature when the configuration carries a key.
///
/// Shared by the MSI and APK paths: both read the same `latest.json` and differ
/// only in what they do with the asset it names. `None` means the manifest has
/// nothing newer than the running build.
#[cfg(any(target_os = "android", target_os = "windows"))]
async fn check_available_update(config: &Config) -> Result<Option<Available>, ApiError> {
    let manifest = fetch_update_document(&config.manifest_url(), MAX_UPDATE_MANIFEST_BYTES).await?;
    let signature = match config.signature_url() {
        Some(url) => Some(fetch_update_document(&url, MAX_UPDATE_MANIFEST_BYTES).await?),
        None => None,
    };
    config
        .check(
            &manifest,
            signature.as_deref(),
            &package_update_platform(&nsh_updater::platform()),
        )
        .map_err(|error| api_err(ApiErrorCode::Update, format!("更新清单不可用：{error}")))
}

#[cfg(any(target_os = "android", target_os = "windows", test))]
fn package_update_platform(platform: &str) -> String {
    if platform.starts_with("windows-") {
        format!("{platform}-msi")
    } else {
        platform.to_owned()
    }
}

/// Where a person installs by hand when the in-app path declines.
#[cfg(any(
    target_os = "android",
    target_os = "macos",
    target_os = "windows",
    target_os = "linux"
))]
fn github_release_page(repo: &str) -> String {
    format!("https://github.com/{repo}/releases/latest")
}

/// A GitHub app has a release page; a custom host's manifest names the archive
/// itself, so that is the best manual destination it can offer.
#[cfg(any(target_os = "macos", target_os = "windows", target_os = "linux"))]
fn manual_release_url(config: &Config, available: &Available) -> String {
    config
        .github
        .as_deref()
        .map_or_else(|| available.url.clone(), github_release_page)
}

/// The package's shipped update configuration and the installation it belongs to.
///
/// `nsh package` writes `nsh-updater.json` and `app.json` into `resources/nsh`,
/// and `nsh-updater`'s installer reads the same pair to decide what it may
/// replace. A development run, or a bundle packaged before the app declared an
/// updater, has no config asset: that is a manual update rather than an error.
#[cfg(any(target_os = "macos", target_os = "windows", target_os = "linux"))]
fn update_installation() -> Option<(Config, nsh_updater::install::Installation)> {
    update_installation_at(&running_executable()?)
}

/// This process' executable, without Linux's ` (deleted)` marker.
///
/// Once an update has swapped the app but before the restart, `current_exe()`
/// names the path the user knows plus that suffix. `nsh-updater` strips it
/// before deciding which installation it is looking at; a second install in
/// that window has to resolve the same one.
#[cfg(any(target_os = "macos", target_os = "windows", target_os = "linux"))]
fn running_executable() -> Option<std::path::PathBuf> {
    let path = std::env::current_exe().ok()?.to_string_lossy().into_owned();
    Some(std::path::PathBuf::from(
        path.strip_suffix(" (deleted)").unwrap_or(&path),
    ))
}

#[cfg(any(target_os = "macos", target_os = "windows", target_os = "linux"))]
fn update_installation_at(
    executable: &std::path::Path,
) -> Option<(Config, nsh_updater::install::Installation)> {
    let root = if cfg!(target_os = "macos") {
        let root = executable.parent()?.parent()?.parent()?.to_path_buf();
        root.extension().filter(|extension| *extension == "app")?;
        root
    } else {
        executable.parent()?.to_path_buf()
    };
    let resources = if cfg!(target_os = "macos") {
        root.join("Contents/Resources/nsh")
    } else {
        root.join("nsh")
    };
    let config_bytes =
        std::fs::read(resources.join("assets").join(nsh_updater::CONFIG_ASSET)).ok()?;
    let config = Config::parse(&config_bytes).ok()?;
    // `of`, not `current`: this helper already resolved `executable`, and
    // `current` would silently go back to `current_exe()`. The package id and
    // config bytes still have to match the bundle's own copies.
    let installation =
        nsh_updater::install::Installation::of(executable, &config.id, &config_bytes)?;
    installation.remove_leftovers();
    Some((config, installation))
}

/// Fetch a manifest or its signature, with the same size cap as the release
/// check. A 404 is the honest answer for a release whose manifest has not been
/// published yet, so it is not folded into "up to date".
#[cfg(any(
    target_os = "android",
    target_os = "macos",
    target_os = "windows",
    target_os = "linux"
))]
async fn fetch_update_document(url: &str, max: usize) -> Result<Vec<u8>, ApiError> {
    let response = update_client()?
        .get(url)
        .timeout(std::time::Duration::from_secs(30))
        .send()
        .await
        .map_err(|error| api_err(ApiErrorCode::Update, format!("读取更新清单失败：{error}")))?;
    if response.status() == reqwest::StatusCode::NOT_FOUND {
        return Err(api_err(
            ApiErrorCode::Update,
            "这个版本还没有应用内更新清单，请从发布页下载",
        ));
    }
    let response = response
        .error_for_status()
        .map_err(|error| api_err(ApiErrorCode::Update, format!("更新服务返回错误：{error}")))?;
    if response
        .content_length()
        .is_some_and(|size| size > max as u64)
    {
        return Err(api_err(ApiErrorCode::Update, "更新清单超过大小限制"));
    }
    let bytes = response
        .bytes()
        .await
        .map_err(|error| api_err(ApiErrorCode::Update, format!("读取更新清单失败：{error}")))?;
    if bytes.len() > max {
        return Err(api_err(ApiErrorCode::Update, "更新清单超过大小限制"));
    }
    Ok(bytes.to_vec())
}

/// Download the archive to a temporary file, checking its size and SHA-256 as
/// it arrives. The installer unpacks this file; a failed download or check
/// removes it instead of leaving a half-written package in the temp directory.
#[cfg(any(target_os = "macos", target_os = "windows", target_os = "linux"))]
async fn download_update_archive(
    available: &Available,
    sha256: &str,
) -> Result<std::path::PathBuf, ApiError> {
    let response = update_client()?
        .get(&available.url)
        .send()
        .await
        .map_err(|error| api_err(ApiErrorCode::Update, format!("下载更新失败：{error}")))?;
    let response = response
        .error_for_status()
        .map_err(|error| api_err(ApiErrorCode::Update, format!("下载更新失败：{error}")))?;
    if let (Some(expected), Some(actual)) = (available.size, response.content_length()) {
        if expected != actual {
            return Err(api_err(
                ApiErrorCode::Update,
                format!("更新包大小不符：清单为 {expected} 字节，服务端为 {actual} 字节"),
            ));
        }
    }
    let suffix = if available.url.ends_with(".tar.gz") {
        "tar.gz"
    } else {
        "zip"
    };
    let path = std::env::temp_dir().join(format!(
        "kitty-pro-update-{}-{}.{suffix}",
        std::process::id(),
        unix_now()
    ));
    let written = write_update_archive(response, &path, sha256, available.size).await;
    if written.is_err() {
        let _ = std::fs::remove_file(&path);
    }
    written.map(|()| path)
}

/// Download a package installer without unpacking it. Signature checks remain
/// the updater configuration's job; size is enforced as the archive download
/// does, so a hostile manifest cannot make the app write freely.
#[cfg(any(target_os = "android", target_os = "windows"))]
async fn download_update_file(available: &Available) -> Result<std::path::PathBuf, ApiError> {
    download_update_file_to(available, &installer_directory()?).await
}

#[cfg(any(target_os = "android", target_os = "windows", test))]
async fn download_update_file_to(
    available: &Available,
    directory: &std::path::Path,
) -> Result<std::path::PathBuf, ApiError> {
    static LOCK: std::sync::OnceLock<tokio::sync::Mutex<()>> = std::sync::OnceLock::new();
    let _guard = LOCK
        .get_or_init(|| tokio::sync::Mutex::new(()))
        .lock()
        .await;
    let Some(sha256) = available.sha256.as_deref() else {
        return Err(api_err(ApiErrorCode::Update, "更新包缺少 SHA-256 校验"));
    };
    let suffix = available
        .url
        .rsplit('/')
        .next()
        .and_then(|name| name.rsplit_once('.'))
        .map(|(_, suffix)| suffix.to_ascii_lowercase())
        .filter(|suffix| matches!(suffix.as_str(), "apk" | "msi"));
    let Some(suffix) = suffix else {
        return Err(api_err(ApiErrorCode::Update, "更新包不是可执行的安装程序"));
    };
    let path = installer_cache::package_path(directory, sha256, &suffix)
        .ok_or_else(|| api_err(ApiErrorCode::Update, "更新包 SHA-256 无效"))?;
    let cached = super::run_native_blocking("校验更新缓存失败", {
        let directory = directory.to_path_buf();
        let path = path.clone();
        let sha256 = sha256.to_owned();
        let size = available.size;
        move || {
            installer_cache::prune(&directory, Some(&path), std::time::SystemTime::now());
            Ok(installer_cache::verified(&path, &sha256, size))
        }
    })
    .await?;
    if cached {
        return Ok(path);
    }
    let _ = std::fs::remove_file(&path);
    let response = update_client()?
        .get(&available.url)
        .send()
        .await
        .map_err(|error| api_err(ApiErrorCode::Update, format!("下载更新失败：{error}")))?;
    let response = response
        .error_for_status()
        .map_err(|error| api_err(ApiErrorCode::Update, format!("下载更新失败：{error}")))?;
    let mut nonce = [0; 8];
    getrandom::fill(&mut nonce)
        .map_err(|error| api_err(ApiErrorCode::Storage, error.to_string()))?;
    let partial = directory.join(format!(
        "kitty-pro-update-{}-{}.part",
        std::process::id(),
        u64::from_ne_bytes(nonce)
    ));
    let written = write_update_archive(response, &partial, sha256, available.size).await;
    if written.is_err() {
        let _ = std::fs::remove_file(&partial);
    }
    written?;
    if let Err(error) = std::fs::rename(&partial, &path) {
        let _ = std::fs::remove_file(&partial);
        return Err(api_err(ApiErrorCode::Storage, error.to_string()));
    }
    Ok(path)
}

/// Where a downloaded installer is written.
///
/// On Android it must be the app's own `filesDir`: NSH's `FilesProvider` serves
/// only the app's private directories, and the system installer reads the APK
/// through a `content://` URI it grants. The desktop MSI path keeps the OS temp
/// directory, which Windows' installer handler reads directly.
#[cfg(any(target_os = "android", target_os = "windows"))]
fn installer_directory() -> Result<std::path::PathBuf, ApiError> {
    #[cfg(target_os = "android")]
    {
        let directory = singbox::android::files_dir()
            .map_err(|error| api_err(ApiErrorCode::Storage, format!("无法确定更新目录：{error}")))?
            .join("updates");
        std::fs::create_dir_all(&directory).map_err(|error| {
            api_err(ApiErrorCode::Storage, format!("创建更新目录失败：{error}"))
        })?;
        Ok(directory)
    }
    #[cfg(not(target_os = "android"))]
    {
        let directory = std::env::temp_dir().join("kitty-pro-updates");
        std::fs::create_dir_all(&directory)
            .map_err(|error| api_err(ApiErrorCode::Storage, error.to_string()))?;
        Ok(directory)
    }
}

#[cfg(any(
    target_os = "android",
    target_os = "macos",
    target_os = "windows",
    target_os = "linux"
))]
async fn write_update_archive(
    mut response: reqwest::Response,
    path: &std::path::Path,
    sha256: &str,
    size: Option<u64>,
) -> Result<(), ApiError> {
    use std::io::Write as _;

    let mut file = std::fs::File::options()
        .write(true)
        .create_new(true)
        .open(path)
        .map_err(|error| {
            api_err(
                ApiErrorCode::Storage,
                format!("创建更新临时文件失败：{error}"),
            )
        })?;
    let mut download = Download::new(sha256, size);
    let mut received = 0_u64;
    while let Some(chunk) = response
        .chunk()
        .await
        .map_err(|error| api_err(ApiErrorCode::Update, format!("下载更新失败：{error}")))?
    {
        received = received.saturating_add(chunk.len() as u64);
        if received > MAX_UPDATE_ARCHIVE_BYTES {
            return Err(api_err(ApiErrorCode::Update, "更新包超过大小限制"));
        }
        download
            .update(&chunk)
            .map_err(|error| api_err(ApiErrorCode::Update, format!("校验更新包失败：{error}")))?;
        file.write_all(&chunk)
            .map_err(|error| api_err(ApiErrorCode::Storage, format!("写入更新包失败：{error}")))?;
    }
    download
        .finish()
        .map_err(|error| api_err(ApiErrorCode::Update, format!("校验更新包失败：{error}")))?;
    file.flush()
        .map_err(|error| api_err(ApiErrorCode::Storage, format!("写入更新包失败：{error}")))?;
    file.sync_all()
        .map_err(|error| api_err(ApiErrorCode::Storage, format!("写入更新包失败：{error}")))?;
    Ok(())
}

#[cfg(any(
    target_os = "android",
    target_os = "macos",
    target_os = "windows",
    target_os = "linux"
))]
fn update_client() -> Result<reqwest::Client, ApiError> {
    reqwest::Client::builder()
        .connect_timeout(std::time::Duration::from_secs(10))
        .timeout(std::time::Duration::from_secs(10 * 60))
        .redirect(reqwest::redirect::Policy::limited(5))
        .user_agent("kitty-pro-updater")
        .build()
        .map_err(|error| api_err(ApiErrorCode::Update, error.to_string()))
}

/// Stop presenting one version as an update until a newer release appears.
pub async fn dismiss_app_update(version: String) -> Result<UpdateSettings, ApiError> {
    #[cfg(not(target_arch = "wasm32"))]
    {
        let _guard = state_lock().lock().await;
        let mut state = super::run_native_blocking("读取更新状态失败", read_state).await?;
        let version = version.trim().to_string();
        if version.len() > 64 {
            return Err(api_err(ApiErrorCode::InvalidInput, "版本号过长"));
        }
        state.snoozed_version = version;
        let saved = state.clone();
        super::run_native_blocking("保存更新忽略项失败", move || write_state(&saved)).await?;
        Ok(state.settings)
    }
    #[cfg(target_arch = "wasm32")]
    {
        let _ = version;
        Err(api_err(ApiErrorCode::Internal, "浏览器端不能写入更新设置"))
    }
}

/// Whether a throttled check may reach GitHub.
///
/// A clock that moved backwards (an NTP correction, a wrong timezone on a phone)
/// must not wedge the check forever, so a future timestamp re-checks.
#[cfg(not(target_arch = "wasm32"))]
fn should_check(now: u64, last_check_at: u64) -> bool {
    // Zero is "never", not "the epoch", so a first run is always due.
    if last_check_at == 0 {
        return true;
    }
    // A timestamp in the future means the clock moved backwards - an NTP
    // correction, a phone that flew across a timezone. Re-check rather than wait
    // out an interval measured against a clock that no longer exists.
    now < last_check_at || now - last_check_at >= UPDATE_CHECK_INTERVAL_SECS
}

/// Turn the persisted state into an answer for the running build.
///
/// The version comparison happens here rather than at fetch time so upgrading
/// this app self-corrects a cached "update available" without waiting for the
/// next check.
#[cfg(not(target_arch = "wasm32"))]
fn status_for(
    target: &ReleaseTarget,
    current_version: &str,
    state: &UpdateState,
    error: Option<String>,
) -> AppUpdateStatus {
    let latest = state.latest.clone();
    let newer = latest
        .as_ref()
        .is_some_and(|release| proxy_core::is_newer_version(current_version, &release.version));
    let snoozed = newer
        && latest
            .as_ref()
            .is_some_and(|release| release.version == state.snoozed_version);
    let resolved = if error.is_some() {
        // A failed check says nothing about whether this build is current, so the
        // previous answer stays visible next to the error.
        if newer {
            AppUpdateState::Available
        } else {
            AppUpdateState::Failed
        }
    } else if newer {
        AppUpdateState::Available
    } else if latest.is_some() || state.settings.last_check_at > 0 {
        // Either the newest release is this one, or the check ran against a
        // repository with no published release at all: both mean "you are on the
        // newest build we have".
        AppUpdateState::UpToDate
    } else {
        AppUpdateState::Idle
    };
    // Resolved once: on Android this reads the packaged updater asset, and the
    // status should not describe two different mechanisms if that read failed
    // between the two calls.
    let mechanism = install_mechanism(target);
    AppUpdateStatus {
        state: resolved,
        current_version: current_version.to_string(),
        latest,
        last_check_at: state.settings.last_check_at,
        snoozed,
        target: target.label(),
        error,
        // Whether this installation has an in-app install path at all. A desktop
        // archive needs a writable directory; an MSI or an APK does not, because
        // the system installer owns the replacement. A browser talking to a
        // packaged server must not inherit the server's directory as an offer.
        can_install: mechanism.is_some(),
        mechanism,
        // Stamped here: this function only exists on the native side, which is
        // the only side that has a clock.
        server_time: unix_now(),
    }
}

/// Whether this process is a packaged desktop app that may replace itself.
///
/// Reads only local files: the release feed decides whether there is an update,
/// while this decides whether the installation is one the updater can swap.
#[cfg(not(target_arch = "wasm32"))]
fn can_install_packaged_update() -> bool {
    #[cfg(any(target_os = "macos", target_os = "windows", target_os = "linux"))]
    {
        update_installation().is_some_and(|(_, installation)| installation.can_install())
    }
    #[cfg(not(any(target_os = "macos", target_os = "windows", target_os = "linux")))]
    {
        false
    }
}

/// Whether this machine should use a package installer rather than a
/// filesystem replacement.
#[cfg(not(target_arch = "wasm32"))]
fn install_mechanism(target: &ReleaseTarget) -> Option<AppUpdateMechanism> {
    match target.kind {
        // The phone hands its APK to the system package installer, but only when
        // the APK carries the updater configuration; a development run does not.
        proxy_core::ReleaseKind::Android => {
            #[cfg(target_os = "android")]
            {
                android_update_config().map(|_| AppUpdateMechanism::Package)
            }
            #[cfg(not(target_os = "android"))]
            {
                None
            }
        }
        proxy_core::ReleaseKind::Desktop => {
            #[cfg(target_os = "windows")]
            {
                // An MSI install owns registry components, so Windows performs the
                // upgrade even though Program Files is not user-writable. The
                // config still has to be present, which `update_installation` reads.
                if windows_install_uses_package() && update_installation().is_some() {
                    return Some(AppUpdateMechanism::Package);
                }
            }
            can_install_packaged_update().then_some(AppUpdateMechanism::Archive)
        }
        // The browser cannot replace the server that serves it.
        proxy_core::ReleaseKind::WebServer => None,
    }
}

/// Whether the running Windows installation is the MSI's rather than a portable
/// copy. `kitty-pro.wxs` installs the marker beside the executable; the
/// uninstall registry is no help here, because Windows keys MSI entries by
/// ProductCode and a stale entry would outlive the files it describes.
#[cfg(target_os = "windows")]
fn windows_install_uses_package() -> bool {
    running_executable()
        .and_then(|executable| {
            executable
                .parent()
                .map(|directory| directory.join("msi-installed.txt"))
        })
        .is_some_and(|marker| marker.is_file())
}

/// Unix seconds on this machine, zero before the epoch.
///
/// The update card renders ages, and a `wasm32` client cannot read a clock at all
/// (`SystemTime::now()` traps there), so the native side - desktop, Android, or
/// the self-hosted web server - stamps every answer with its own time instead.
#[cfg(not(target_arch = "wasm32"))]
fn unix_now() -> u64 {
    std::time::SystemTime::now()
        .duration_since(std::time::UNIX_EPOCH)
        .map(|elapsed| elapsed.as_secs())
        .unwrap_or_default()
}

/// Ask GitHub for the newest release and pick the asset for `target`.
#[cfg(not(target_arch = "wasm32"))]
async fn fetch_release(target: &ReleaseTarget) -> Result<Option<AppRelease>, ApiError> {
    use std::time::Duration;

    let client = reqwest::Client::builder()
        .connect_timeout(Duration::from_secs(10))
        .timeout(Duration::from_secs(20))
        .redirect(reqwest::redirect::Policy::limited(5))
        // GitHub requires a User-Agent; the shell's own version is not known
        // here (the client passes it in the request), and it is not needed.
        .user_agent("kitty-pro-update-check")
        .build()
        .map_err(|error| api_err(ApiErrorCode::Update, error.to_string()))?;
    let response = client
        .get(format!(
            "https://api.github.com/repos/{UPDATE_REPO}/releases/latest"
        ))
        .header(reqwest::header::ACCEPT, "application/vnd.github+json")
        .send()
        .await
        .map_err(|error| api_err(ApiErrorCode::Update, format!("检查更新失败: {error}")))?;
    if response.status() == reqwest::StatusCode::NOT_FOUND {
        // A repository with no published release answers 404. That is "nothing to
        // install", not a failure worth showing as one.
        return Ok(None);
    }
    let response = response
        .error_for_status()
        .map_err(|error| api_err(ApiErrorCode::Update, format!("更新服务返回错误: {error}")))?;
    if response
        .content_length()
        .is_some_and(|size| size > MAX_RELEASE_BYTES as u64)
    {
        return Err(api_err(ApiErrorCode::Update, "更新信息超过 1 MiB 限制"));
    }
    let bytes = response
        .bytes()
        .await
        .map_err(|error| api_err(ApiErrorCode::Update, format!("读取更新信息失败: {error}")))?;
    if bytes.len() > MAX_RELEASE_BYTES {
        return Err(api_err(ApiErrorCode::Update, "更新信息超过 1 MiB 限制"));
    }
    let release: GitHubRelease = serde_json::from_slice(&bytes)
        .map_err(|error| api_err(ApiErrorCode::Update, format!("更新信息格式错误: {error}")))?;
    Ok(release_for(&release, target))
}

/// Reduce a GitHub release to what this installation needs.
///
/// Reached only from the native fetch (and its tests): a browser build asks its
/// server rather than parsing a release document itself.
#[allow(dead_code)]
fn release_for(release: &GitHubRelease, target: &ReleaseTarget) -> Option<AppRelease> {
    let tag = release.tag_name.trim();
    let version = tag.strip_prefix(['v', 'V']).unwrap_or(tag).to_string();
    if version.is_empty() || proxy_core::ReleaseVersion::parse(&version).is_none() {
        return None;
    }
    let asset = select_asset(&release.assets, target);
    let title = release
        .name
        .as_deref()
        .map(str::trim)
        .filter(|name| !name.is_empty())
        .unwrap_or(&format!("v{version}"))
        .to_string();
    Some(AppRelease {
        version,
        title,
        url: release_url(release.html_url.as_deref()),
        notes: release.notes(),
        published_at: release.published_at.clone(),
        prerelease: release.prerelease,
        asset: asset.map(|asset| asset.name.clone()),
        asset_size: asset.map(|asset| asset.size).unwrap_or_default(),
    })
}

/// The release page this card links to.
///
/// GitHub's `html_url` is a field in a document fetched over the network, and it
/// ends up as the `href` of the card's primary action, so it is accepted only as
/// an `http(s)` URL. Anything else - absent, blank, or a scheme like
/// `javascript:` - falls back to the repository's release list, which is a
/// correct answer for every release and is built from a compile-time constant the
/// network cannot influence.
///
/// The rest of this module already refuses to allocate freely on a hostile
/// redirect; a link the user clicks deserves the same suspicion.
/// Hosts a fetched release page may live on. `html_url` becomes the card's
/// primary `href`, so S12 pins it to GitHub-controlled hosts; a fork set via
/// KITTY_UPDATE_REPO still resolves to `github.com`, which is in this list.
/// Anything else falls back to the compile-time repository URL.
const RELEASE_ALLOWED_HOSTS: [&str; 3] = [
    "github.com",
    "api.github.com",
    "objects.githubusercontent.com",
];

fn release_url(html_url: Option<&str>) -> String {
    let fallback = || format!("https://github.com/{UPDATE_REPO}/releases");
    let Some(url) = html_url.map(str::trim) else {
        return fallback();
    };
    // The whole scheme up to `://` has to equal `http` or `https`, compared
    // case-insensitively. That is what rejects `javascript:alert(1)` (no `://` at
    // all, or the wrong scheme), a lookalike like `httpsx://`, and `https://`
    // with nothing after it - an empty authority is not a link either.
    let scheme_end = match url.find("://") {
        Some(index) => index,
        None => return fallback(),
    };
    let scheme = &url[..scheme_end];
    if !matches!(scheme.to_ascii_lowercase().as_str(), "http" | "https")
        || url.len() <= scheme_end + 3
    {
        return fallback();
    }
    // Scheme alone is not enough: the host must be one of the GitHub domains
    // above, so a tampered `html_url` cannot send the user elsewhere.
    if !release_host_allowed(&url[scheme_end + 3..]) {
        return fallback();
    }
    url.to_string()
}

/// Extract the host from the part after `scheme://` and check the allow-list.
/// Strips userinfo and port and tolerates a trailing DNS dot.
fn release_host_allowed(rest: &str) -> bool {
    let authority = rest.split(['/', '?', '#']).next().unwrap_or("");
    // Reject embedded credentials (`user:pass@host`) outright.
    if authority.contains('@') {
        return false;
    }
    let host = authority
        .rsplit_once(':')
        .map_or(authority, |(host, _)| host)
        .trim_matches(|c| c == '[' || c == ']')
        .trim_end_matches('.')
        .to_ascii_lowercase();
    RELEASE_ALLOWED_HOSTS.contains(&host.as_str())
}

/// What is remembered between runs.
#[cfg(not(target_arch = "wasm32"))]
#[derive(Debug, Clone, PartialEq, Eq, Serialize, Deserialize, Default)]
struct UpdateState {
    #[serde(default)]
    settings: UpdateSettings,
    #[serde(default)]
    latest: Option<AppRelease>,
    /// Newest release the user chose to ignore. Compared by version, so the next
    /// release asks again.
    #[serde(default)]
    snoozed_version: String,
}

/// `<data dir>/update.json`, beside `profile.json` and `sync.json`.
#[cfg(not(target_arch = "wasm32"))]
fn update_state_path() -> Result<std::path::PathBuf, ApiError> {
    super::profile_path()?
        .parent()
        .map(|directory| directory.join("update.json"))
        .ok_or_else(|| api_err(ApiErrorCode::Storage, "无法确定更新状态目录"))
}

/// Read the remembered state, falling back to defaults for anything unreadable.
///
/// A file that cannot be parsed reads as "nothing remembered" rather than as an
/// error. The alternative is permanent: every read would fail the same way, so
/// the card would sit on "尚未检查" for the rest of the installation's life and
/// the only cure is deleting the file by hand. Falling back also self-repairs,
/// because the next check writes a valid file over it.
///
/// What a fallback costs is a snooze and an opted-out auto-check, both of which
/// are re-settable from the card; what it buys is a feature that still works.
/// Genuine I/O failures on the directory itself (a read-only volume, a path the
/// app cannot stat) still surface, because defaults would not fix those and the
/// write path has to report them anyway.
#[cfg(not(target_arch = "wasm32"))]
fn read_state() -> Result<UpdateState, ApiError> {
    let path = update_state_path()?;
    match std::fs::read(&path) {
        Ok(bytes) => Ok(serde_json::from_slice(&bytes).unwrap_or_default()),
        Err(error) if error.kind() == std::io::ErrorKind::NotFound => Ok(UpdateState::default()),
        Err(error) => Err(api_err(
            ApiErrorCode::Storage,
            format!("读取更新状态失败: {error}"),
        )),
    }
}

/// Write the state file without ever leaving a half-written one behind.
///
/// The payload is public information plus one boolean, so it does not need the
/// private-file treatment `sync.json` gets, but it does need to survive a crash:
/// a corrupt file would otherwise black-hole the card until it was deleted by
/// hand. Defaults cover a missing file, so writing is best-effort by design.
#[cfg(not(target_arch = "wasm32"))]
fn write_state(state: &UpdateState) -> Result<(), ApiError> {
    use std::io::Write;

    let path = update_state_path()?;
    let parent = path
        .parent()
        .ok_or_else(|| api_err(ApiErrorCode::Storage, "更新状态目录无效"))?;
    std::fs::create_dir_all(parent).map_err(|error| {
        api_err(
            ApiErrorCode::Storage,
            format!("创建更新状态目录失败: {error}"),
        )
    })?;
    if let Ok(metadata) = std::fs::symlink_metadata(&path) {
        if metadata.file_type().is_symlink() {
            return Err(api_err(ApiErrorCode::Storage, "更新状态路径不能是符号链接"));
        }
    }
    let bytes = serde_json::to_vec_pretty(state).map_err(|error| {
        api_err(
            ApiErrorCode::Storage,
            format!("序列化更新状态失败: {error}"),
        )
    })?;
    let temporary = path.with_extension(format!("{}.tmp", std::process::id()));
    let mut file = std::fs::File::create(&temporary)
        .map_err(|error| api_err(ApiErrorCode::Storage, format!("写入更新状态失败: {error}")))?;
    if let Err(error) = file.write_all(&bytes).and_then(|_| file.sync_all()) {
        drop(file);
        let _ = std::fs::remove_file(&temporary);
        return Err(api_err(
            ApiErrorCode::Storage,
            format!("写入更新状态失败: {error}"),
        ));
    }
    drop(file);
    #[cfg(windows)]
    if path.exists() {
        let _ = std::fs::remove_file(&path);
    }
    std::fs::rename(&temporary, &path)
        .map_err(|error| api_err(ApiErrorCode::Storage, format!("保存更新状态失败: {error}")))?;
    Ok(())
}

#[cfg(not(target_arch = "wasm32"))]
fn state_lock() -> &'static tokio::sync::Mutex<()> {
    use std::sync::OnceLock;

    static LOCK: OnceLock<tokio::sync::Mutex<()>> = OnceLock::new();
    LOCK.get_or_init(|| tokio::sync::Mutex::new(()))
}

#[cfg(test)]
mod tests {
    use super::*;
    use proxy_core::ReleaseKind;

    fn target(kind: ReleaseKind, os: &str, arch: &str) -> ReleaseTarget {
        ReleaseTarget {
            kind,
            os: os.to_string(),
            arch: arch.to_string(),
        }
    }

    fn release(tag: &str, assets: &[&str]) -> GitHubRelease {
        GitHubRelease {
            tag_name: tag.to_string(),
            name: Some(format!("Release {tag}")),
            body: Some("- something new".to_string()),
            html_url: Some(format!(
                "https://github.com/{UPDATE_REPO}/releases/tag/{tag}"
            )),
            published_at: Some("2026-11-03T00:00:00Z".to_string()),
            prerelease: false,
            assets: assets
                .iter()
                .map(|name| proxy_core::GitHubReleaseAsset {
                    name: (*name).to_string(),
                    size: 1024,
                    browser_download_url: format!("https://download.example/{name}"),
                })
                .collect(),
        }
    }

    #[test]
    fn a_check_is_due_once_a_day_has_passed() {
        // Never checked is always due, whatever the clock says.
        assert!(should_check(0, 0));
        assert!(should_check(1_730_000_000, 0));
        assert!(!should_check(1_000, 1_000));
        // One second short of the interval is still throttled.
        assert!(!should_check(UPDATE_CHECK_INTERVAL_SECS, 1));
        assert!(should_check(UPDATE_CHECK_INTERVAL_SECS + 1, 1));
        // A clock that jumped backwards must not wedge the check forever.
        assert!(should_check(500, 10_000));
    }

    #[test]
    fn the_macos_release_offers_the_dmg_not_the_web_archive() {
        let release = release(
            "v1.0.9",
            &[
                "Kitty-Pro-web-macos.tar.gz",
                "Kitty-Pro-arm64-v8a.apk",
                "KittyPro_1.0.9_aarch64.dmg",
                "KittyPro_1.0.9_aarch64.dmg.sha256",
            ],
        );
        let current = target(ReleaseKind::Desktop, "macos", "aarch64");
        let app = release_for(&release, &current).expect("release should be usable");

        assert_eq!(app.version, "1.0.9");
        assert_eq!(app.asset.as_deref(), Some("KittyPro_1.0.9_aarch64.dmg"));
        assert_eq!(app.asset_size, 1024);
        assert_eq!(app.notes.as_deref(), Some("- something new"));

        let status = status_for(
            &current,
            "1.0.8",
            &UpdateState {
                latest: Some(app),
                ..UpdateState::default()
            },
            None,
        );
        assert_eq!(status.state, AppUpdateState::Available);
        assert!(!status.snoozed);
    }

    #[test]
    fn being_up_to_date_is_reported_as_such() {
        let release = release("v1.0.9", &["KittyPro_1.0.9_aarch64.dmg"]);
        let current = target(ReleaseKind::Desktop, "macos", "aarch64");
        let app = release_for(&release, &current).expect("release should be usable");
        let status = status_for(
            &current,
            "1.0.9",
            &UpdateState {
                latest: Some(app),
                ..UpdateState::default()
            },
            None,
        );
        assert_eq!(status.state, AppUpdateState::UpToDate);
    }

    #[test]
    fn upgrading_the_app_clears_a_cached_prompt_without_a_new_check() {
        let release = release("v1.0.9", &["KittyPro_1.0.9_aarch64.dmg"]);
        let current = target(ReleaseKind::Desktop, "macos", "aarch64");
        let app = release_for(&release, &current).expect("release should be usable");
        let state = UpdateState {
            latest: Some(app),
            ..UpdateState::default()
        };

        assert_eq!(
            status_for(&current, "1.0.8", &state, None).state,
            AppUpdateState::Available
        );
        assert_eq!(
            status_for(&current, "1.0.9", &state, None).state,
            AppUpdateState::UpToDate
        );
    }

    #[test]
    fn a_release_without_a_package_for_this_target_says_so() {
        let release = release("v1.1.0", &["Kitty-Pro-windows-x86_64.msi"]);
        let current = target(ReleaseKind::Desktop, "linux", "aarch64");
        let app = release_for(&release, &current).expect("release should be usable");

        // The release exists and is newer, but there is nothing to hand over.
        assert_eq!(app.asset, None);
        let status = status_for(
            &current,
            "1.0.9",
            &UpdateState {
                latest: Some(app),
                ..UpdateState::default()
            },
            None,
        );
        assert_eq!(status.state, AppUpdateState::Available);
        assert_eq!(status.target, "桌面版 · linux · aarch64");
    }

    #[test]
    fn the_manifest_models_a_package_installer_and_an_archive() {
        let package = AppUpdateInstall::Package(AppUpdatePackageInstall {
            version: "1.0.10".to_string(),
            installer_path: r"C:\Users\me\AppData\Local\Temp\Kitty-Pro.msi".to_string(),
        });

        assert_eq!(
            serde_json::to_value(&package).expect("package should serialize"),
            serde_json::json!({
                "package": {
                    "version": "1.0.10",
                    "installer_path": r"C:\Users\me\AppData\Local\Temp\Kitty-Pro.msi",
                }
            })
        );
        assert_eq!(
            serde_json::from_value::<AppUpdateInstall>(serde_json::json!({
                "archive": {"version": "1.0.10"}
            }))
            .expect("archive should deserialize"),
            AppUpdateInstall::Archive {
                version: "1.0.10".to_string()
            }
        );
    }

    #[test]
    fn portable_windows_and_msi_installs_select_different_packages() {
        let config = Config::parse(
            br#"{
            "id":"com.kitty.pro","version":"1.0.23","github":"fagao-ai/kitty-pro"
        }"#,
        )
        .unwrap();
        let manifest = br#"{
            "id":"com.kitty.pro","version":"1.0.24",
            "platforms":{
                "windows-x86_64":{"url":"portable.zip"},
                "windows-x86_64-msi":{"url":"installer.msi"},
                "android":{"url":"release.apk"}
            }
        }"#;
        let portable = config
            .check(manifest, None, "windows-x86_64")
            .unwrap()
            .unwrap();
        let msi = config
            .check(manifest, None, &package_update_platform("windows-x86_64"))
            .unwrap()
            .unwrap();
        let android = config
            .check(manifest, None, &package_update_platform("android"))
            .unwrap()
            .unwrap();
        assert!(portable.url.ends_with("portable.zip"));
        assert!(msi.url.ends_with("installer.msi"));
        assert!(android.url.ends_with("release.apk"));
    }

    #[tokio::test]
    async fn a_verified_apk_retry_reuses_the_cache_without_a_network_request() {
        use sha2::{Digest, Sha256};
        let directory =
            std::env::temp_dir().join(format!("kitty-apk-retry-{}", std::process::id()));
        std::fs::create_dir_all(&directory).unwrap();
        let sha256 = format!("{:x}", Sha256::digest(b"verified apk"));
        let path = installer_cache::package_path(&directory, &sha256, "apk").unwrap();
        std::fs::write(&path, b"verified apk").unwrap();
        let mut available = Available::default();
        available.url = "http://127.0.0.1:1/unreachable.apk".to_owned();
        available.sha256 = Some(sha256);
        available.size = Some(12);
        for _ in 0..2 {
            assert_eq!(
                download_update_file_to(&available, &directory)
                    .await
                    .unwrap(),
                path
            );
        }
        std::fs::write(&path, b"tampered apk").unwrap();
        assert!(download_update_file_to(&available, &directory)
            .await
            .is_err());
        assert!(!path.exists());
        std::fs::remove_dir_all(directory).unwrap();
    }

    #[tokio::test]
    async fn only_a_verified_download_is_published_in_the_installer_cache() {
        use sha2::{Digest, Sha256};
        use std::io::{Read, Write};
        let directory =
            std::env::temp_dir().join(format!("kitty-apk-download-{}", std::process::id()));
        std::fs::create_dir_all(&directory).unwrap();
        for payload in [b"verified apk", b"tampered apk"] {
            let listener = std::net::TcpListener::bind("127.0.0.1:0").unwrap();
            let address = listener.local_addr().unwrap();
            let server = std::thread::spawn(move || {
                let (mut stream, _) = listener.accept().unwrap();
                let mut request = [0; 4096];
                let _ = stream.read(&mut request).unwrap();
                write!(
                    stream,
                    "HTTP/1.1 200 OK\r\nContent-Length: {}\r\nConnection: close\r\n\r\n",
                    payload.len()
                )
                .unwrap();
                stream.write_all(payload).unwrap();
            });
            let sha256 = format!("{:x}", Sha256::digest(b"verified apk"));
            let path = installer_cache::package_path(&directory, &sha256, "apk").unwrap();
            let _ = std::fs::remove_file(&path);
            let mut available = Available::default();
            available.url = format!("http://{address}/update.apk");
            available.sha256 = Some(sha256);
            available.size = Some(12);
            let result = download_update_file_to(&available, &directory).await;
            server.join().unwrap();
            if payload == b"verified apk" {
                assert_eq!(result.unwrap(), path);
                assert_eq!(std::fs::read(&path).unwrap(), payload);
            } else {
                assert!(result.is_err());
                assert!(!path.exists());
            }
            assert!(std::fs::read_dir(&directory).unwrap().all(|entry| {
                entry
                    .unwrap()
                    .path()
                    .extension()
                    .and_then(|value| value.to_str())
                    != Some("part")
            }));
        }
        std::fs::remove_dir_all(directory).unwrap();
    }

    #[test]
    fn ignoring_a_version_holds_until_the_next_release() {
        let current = target(ReleaseKind::Desktop, "macos", "aarch64");
        let state = UpdateState {
            latest: Some(
                release_for(
                    &release("v1.0.9", &["KittyPro_1.0.9_aarch64.dmg"]),
                    &current,
                )
                .expect("fixture"),
            ),
            snoozed_version: "1.0.9".to_string(),
            ..UpdateState::default()
        };

        let status = status_for(&current, "1.0.8", &state, None);
        assert!(status.snoozed);

        let newer = UpdateState {
            latest: Some(
                release_for(
                    &release("v1.0.10", &["KittyPro_1.0.10_aarch64.dmg"]),
                    &current,
                )
                .expect("fixture"),
            ),
            snoozed_version: state.snoozed_version.clone(),
            ..UpdateState::default()
        };
        let status = status_for(&current, "1.0.8", &newer, None);
        assert!(!status.snoozed);
        assert_eq!(status.state, AppUpdateState::Available);
    }

    #[test]
    fn a_failed_check_keeps_the_previous_answer_visible() {
        let current = target(ReleaseKind::Desktop, "macos", "aarch64");
        let state = UpdateState {
            latest: Some(
                release_for(
                    &release("v1.0.9", &["KittyPro_1.0.9_aarch64.dmg"]),
                    &current,
                )
                .expect("fixture"),
            ),
            ..UpdateState::default()
        };

        let failed = status_for(&current, "1.0.8", &state, Some("timeout".to_string()));
        assert_eq!(failed.state, AppUpdateState::Available);
        assert_eq!(failed.error.as_deref(), Some("timeout"));

        let empty = UpdateState {
            settings: UpdateSettings {
                auto_check: true,
                last_check_at: 42,
            },
            ..UpdateState::default()
        };
        let failed = status_for(&current, "1.0.8", &empty, Some("timeout".to_string()));
        assert_eq!(failed.state, AppUpdateState::Failed);
        assert_eq!(failed.last_check_at, 42);
    }

    #[test]
    fn a_release_with_an_unreadable_tag_is_dropped() {
        let current = target(ReleaseKind::Desktop, "macos", "aarch64");
        for tag in ["", "latest", "v", "1.2.3.4"] {
            assert!(
                release_for(&release(tag, &["KittyPro_1.0.9_aarch64.dmg"]), &current).is_none(),
                "tag {tag:?} should not produce an update"
            );
        }
    }

    #[test]
    fn only_an_http_release_page_ever_becomes_the_link() {
        // `html_url` is a field of a fetched document and lands in the card's
        // primary `href`, so a non-web scheme must not reach the anchor. Only
        // GitHub-controlled hosts are accepted (S12).
        assert_eq!(
            release_url(Some("https://github.com/owner/repo/releases/tag/v1.0.9")),
            "https://github.com/owner/repo/releases/tag/v1.0.9"
        );
        assert_eq!(
            release_url(Some("  http://api.github.com/repos/owner/repo  ")),
            "http://api.github.com/repos/owner/repo"
        );
        // Case-insensitive scheme, but a lookalike is still rejected.
        assert_eq!(
            release_url(Some("HTTPS://objects.githubusercontent.com/asset")),
            "HTTPS://objects.githubusercontent.com/asset"
        );
        let fallback = format!("https://github.com/{UPDATE_REPO}/releases");
        for hostile in [
            "javascript:alert(1)",
            "JaVaScRiPt:alert(1)",
            "file:///etc/passwd",
            "data:text/html;base64,PHNjcmlwdD4=",
            "httpsx://github.example",
            "https:",
            "//github.example/v1.0.9",
            // A valid http(s) URL on a non-GitHub host must also fall back.
            "https://evil.example/releases/v1.0.9",
            "https://github.example.evil.com/v1.0.9",
            "https://user:pass@github.com/owner/repo",
            "https://localhost/releases",
            "",
            "   ",
        ] {
            assert_eq!(
                release_url(Some(hostile)),
                fallback,
                "{hostile:?} must not become a link"
            );
        }
        assert_eq!(release_url(None), fallback);

        // End to end: the card reads this off `AppRelease::url`.
        let mut fixture = release("v1.0.9", &["KittyPro_1.0.9_aarch64.dmg"]);
        fixture.html_url = Some("javascript:alert(1)".to_string());
        let current = target(ReleaseKind::Desktop, "macos", "aarch64");
        let app = release_for(&fixture, &current).expect("fixture");
        assert_eq!(app.url, fallback);
    }

    #[test]
    fn the_state_file_round_trips_and_defaults_are_safe() {
        let written = UpdateState {
            settings: UpdateSettings {
                auto_check: false,
                last_check_at: 100,
            },
            latest: Some(AppRelease {
                version: "1.0.9".to_string(),
                title: "v1.0.9".to_string(),
                url: "https://github.example/v1.0.9".to_string(),
                notes: Some("- new".to_string()),
                published_at: None,
                prerelease: false,
                asset: Some("KittyPro_1.0.9_aarch64.dmg".to_string()),
                asset_size: 7,
            }),
            snoozed_version: String::new(),
        };
        let json = serde_json::to_string(&written).expect("state should serialize");
        let read: UpdateState = serde_json::from_str(&json).expect("state should deserialize");
        assert_eq!(read, written);

        // A missing or hand-edited file must decode to something that never
        // claims an update and never reports a failure.
        let bare: UpdateState = serde_json::from_str("{}").expect("empty state should decode");
        assert_eq!(bare, UpdateState::default());
        let current = target(ReleaseKind::Desktop, "macos", "aarch64");
        let status = status_for(&current, "1.0.9", &bare, None);
        assert_eq!(status.state, AppUpdateState::Idle);
        assert!(bare.settings.last_check_at == 0 && should_check(0, bare.settings.last_check_at));
    }

    #[test]
    fn a_half_written_state_file_falls_back_instead_of_failing_forever() {
        // An interrupted write leaves a file that parses as nothing. Erroring on
        // it would fail every later read the same way, stranding the card on
        // "尚未检查" until somebody deleted the file by hand.
        let parsed: Result<UpdateState, _> = serde_json::from_slice(b"{ broken");
        let recovered = parsed.unwrap_or_default();
        assert_eq!(recovered, UpdateState::default());

        let current = target(ReleaseKind::Desktop, "macos", "aarch64");
        let status = status_for(&current, "1.0.9", &recovered, None);
        assert_eq!(status.state, AppUpdateState::Idle);
        // Idle with no clock means the card offers a check rather than claiming
        // an age it has no way to know.
        assert_eq!(status.last_check_at, 0);
        assert!(should_check(1_000, recovered.settings.last_check_at));
    }

    #[test]
    fn auto_check_defaults_on_but_survives_being_turned_off() {
        assert!(UpdateSettings::default().auto_check);
        let restored: UpdateSettings =
            serde_json::from_str(r#"{"auto_check":false,"last_check_at":9}"#)
                .expect("settings should decode");
        assert!(!restored.auto_check);
        assert_eq!(restored.last_check_at, 9);
    }
}

#[cfg(all(test, not(target_arch = "wasm32")))]
mod live {
    use super::*;
    use proxy_core::ReleaseKind;

    /// Pull the real newest release and show what each shell would be offered.
    ///
    /// This is the drift guard for asset naming: rename a package in the release
    /// workflow and the matching target starts printing `asset: None` here.
    #[tokio::test]
    #[ignore = "requires live network access to the GitHub Releases API"]
    async fn live_release_offers_one_package_per_shipped_platform() {
        let targets = [
            ("Desktop", ReleaseKind::Desktop, "macos", "aarch64"),
            ("Desktop", ReleaseKind::Desktop, "windows", "x86_64"),
            ("Desktop", ReleaseKind::Desktop, "linux", "x86_64"),
            ("Mobile", ReleaseKind::Android, "android", "aarch64"),
            ("Web Control", ReleaseKind::WebServer, "linux", "x86_64"),
        ];
        let mut unhandled = Vec::new();
        for (platform, kind, os, arch) in targets {
            let target = ReleaseTarget {
                kind,
                os: os.to_string(),
                arch: arch.to_string(),
            };
            let detected = ReleaseTarget::detect(platform).expect("platform should be updatable");
            assert_eq!(detected.kind, target.kind, "kind for {platform}");
            let release = fetch_release(&target)
                .await
                .expect("live check should succeed")
                .expect("the repository publishes releases");
            eprintln!(
                "{platform} {os}/{arch} -> v{} {:?}",
                release.version, release.asset
            );
            if release.asset.is_none() {
                unhandled.push(target.label());
            }
            assert!(
                proxy_core::is_newer_version(env!("CARGO_PKG_VERSION"), &release.version)
                    || release.version == env!("CARGO_PKG_VERSION"),
                "live release v{} should not be older than this build",
                release.version
            );
        }
        assert!(
            unhandled.is_empty(),
            "no package matched: {}",
            unhandled.join(", ")
        );
    }
}
