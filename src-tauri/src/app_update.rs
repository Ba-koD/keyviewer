use minisign_verify::{PublicKey, Signature};
use reqwest::blocking::Client;
use serde::{Deserialize, Serialize};
use std::cmp::Ordering;
use std::fs;
use std::path::{Path, PathBuf};
use std::process::Command;
use std::time::Duration;

#[cfg(target_os = "windows")]
use std::os::windows::process::CommandExt;

pub const CURRENT_VERSION: &str = env!("CARGO_PKG_VERSION");

const GITHUB_LATEST_RELEASE_URL: &str =
    "https://api.github.com/repos/Ba-koD/keyviewer/releases/latest";
const GITHUB_RELEASES_URL: &str =
    "https://api.github.com/repos/Ba-koD/keyviewer/releases?per_page=100";
const USER_AGENT: &str = "KeyQueueViewer";

/// Oldest release the picker will install. 1.1.8 is the first signed release, and
/// anything older has no signature this build could check.
const OLDEST_SELECTABLE: VersionParts = VersionParts {
    major: 1,
    minor: 1,
    patch: 8,
};

/// Public half of the update signing key. The private half only exists in the
/// `release-signing` environment, so replacing a release file is not enough to get
/// it installed. See docs/UPDATE-SIGNING.md.
const SIGNING_KEY_FILE: &str = include_str!("../update-signing.pub");
const SIGNATURE_SUFFIX: &str = ".minisig";

/// The release workflow publishes one portable binary per platform. This mirrors
/// the names it produces so a build only ever offers the asset it can install.
#[derive(Clone, Copy, Debug, PartialEq, Eq)]
enum UpdatePlatform {
    Windows,
    MacOs { arm: bool },
    Linux,
}

impl UpdatePlatform {
    fn current() -> Self {
        if cfg!(target_os = "windows") {
            Self::Windows
        } else if cfg!(target_os = "macos") {
            Self::MacOs {
                arm: cfg!(target_arch = "aarch64"),
            }
        } else {
            Self::Linux
        }
    }

    /// Stable, unversioned asset name.
    fn stable_asset(self) -> String {
        match self {
            Self::Windows => "KBQV-windows-x64.exe".to_string(),
            Self::MacOs { arm } => format!("KBQV-macos-{}", if arm { "arm64" } else { "x64" }),
            Self::Linux => "KBQV-linux-x64".to_string(),
        }
    }

    /// Versioned variant of the same build.
    fn versioned_asset(self, version: VersionParts) -> String {
        match self {
            Self::Windows => format!("KBQV-{}-windows-x64.exe", version),
            Self::MacOs { arm } => format!(
                "KBQV-{}-macos-{}",
                version,
                if arm { "arm64" } else { "x64" }
            ),
            Self::Linux => format!("KBQV-{}-linux-x64", version),
        }
    }

    /// Loose match for an asset from an older naming scheme. Archives are skipped:
    /// the installer replaces the executable directly and never unpacks.
    ///
    /// On Windows a `.exe` is proof enough of the platform, which is what lets the
    /// picker reach releases from before the current naming convention. Elsewhere
    /// the file name is the only signal, so those stay strict.
    fn matches(self, name: &str) -> bool {
        let name = name.to_ascii_lowercase();
        if name.ends_with(SIGNATURE_SUFFIX) {
            return false;
        }
        match self {
            Self::Windows => {
                name.ends_with(".exe") && !name.contains("linux") && !name.contains("macos")
            }
            Self::MacOs { arm } => {
                name.starts_with("kbqv-")
                    && name.contains("macos")
                    && name.contains(if arm { "arm64" } else { "x64" })
                    && !name.ends_with(".zip")
            }
            Self::Linux => {
                name.starts_with("kbqv-")
                    && name.contains("linux")
                    && !name.ends_with(".zip")
                    && !name.ends_with(".tar.gz")
            }
        }
    }

    fn label(self) -> &'static str {
        match self {
            Self::Windows => "Windows",
            Self::MacOs { .. } => "macOS",
            Self::Linux => "Linux",
        }
    }

    /// File name the downloaded asset is staged under.
    fn staged_file_name(self) -> &'static str {
        match self {
            Self::Windows => "KBQV.exe",
            _ => "KBQV",
        }
    }
}

/// One installable release, as offered in the launcher's version picker.
#[derive(Clone, Debug, Serialize)]
pub struct ReleaseOption {
    pub version: String,
    pub tag_name: String,
    pub release_url: String,
    pub asset_name: String,
    pub asset_size: Option<u64>,
    /// True for the version already running, which stays installable so a broken
    /// copy can be replaced with the same build.
    pub is_current: bool,
}

#[derive(Clone, Debug, Serialize)]
pub struct ReleaseUpdate {
    pub current_version: String,
    pub latest_version: String,
    pub tag_name: String,
    pub release_url: String,
    pub asset_name: String,
    pub asset_size: Option<u64>,
    #[serde(skip_serializing)]
    download_url: String,
    #[serde(skip_serializing)]
    signature_url: String,
}

#[derive(Deserialize)]
struct GithubRelease {
    tag_name: String,
    html_url: String,
    assets: Vec<GithubAsset>,
}

#[derive(Deserialize)]
struct GithubAsset {
    name: String,
    browser_download_url: String,
    size: Option<u64>,
}

#[derive(Clone, Copy, Debug, PartialEq, Eq)]
struct VersionParts {
    major: u64,
    minor: u64,
    patch: u64,
}

pub fn check_latest_release() -> Result<Option<ReleaseUpdate>, String> {
    let client = http_client()?;
    let Some(release) = fetch_latest_versioned_release(&client)? else {
        return Ok(None);
    };

    let current_version = parse_version(CURRENT_VERSION)
        .ok_or_else(|| format!("Current app version is invalid: {}", CURRENT_VERSION))?;
    let latest_version = parse_version(&release.tag_name)
        .ok_or_else(|| format!("Latest release tag is not a version: {}", release.tag_name))?;

    if latest_version <= current_version {
        return Ok(None);
    }

    let platform = UpdatePlatform::current();
    let asset = select_update_asset(&release.assets, latest_version).ok_or_else(|| {
        format!(
            "No {} update asset was found in release {}",
            platform.label(),
            release.tag_name
        )
    })?;
    let signature = signature_asset(&release.assets, asset)
        .ok_or_else(|| format!("Release {} is not signed.", release.tag_name))?;

    Ok(Some(ReleaseUpdate {
        current_version: CURRENT_VERSION.to_string(),
        latest_version: latest_version.to_string(),
        tag_name: release.tag_name,
        release_url: release.html_url,
        asset_name: asset.name.clone(),
        asset_size: asset.size,
        download_url: asset.browser_download_url.clone(),
        signature_url: signature.browser_download_url.clone(),
    }))
}

pub fn install_latest_update() -> Result<(), String> {
    let Some(update) = check_latest_release()? else {
        return Err("No newer release is available.".to_string());
    };

    install_and_restart(&update)
}

fn fetch_latest_versioned_release(client: &Client) -> Result<Option<GithubRelease>, String> {
    match client
        .get(GITHUB_LATEST_RELEASE_URL)
        .send()
        .map_err(|e| format!("Failed to request GitHub latest release: {}", e))
        .and_then(|response| {
            response
                .error_for_status()
                .map_err(|e| format!("GitHub latest release request failed: {}", e))
        })
        .and_then(|response| {
            response
                .json::<GithubRelease>()
                .map_err(|e| format!("Failed to decode GitHub latest release: {}", e))
        }) {
        Ok(release) if parse_version(&release.tag_name).is_some() => return Ok(Some(release)),
        Ok(_) | Err(_) => {}
    }

    Ok(fetch_releases(client)?
        .into_iter()
        .filter_map(|release| parse_version(&release.tag_name).map(|version| (version, release)))
        .max_by(|(left, _), (right, _)| left.cmp(right))
        .map(|(_, release)| release))
}

fn fetch_releases(client: &Client) -> Result<Vec<GithubRelease>, String> {
    client
        .get(GITHUB_RELEASES_URL)
        .send()
        .map_err(|e| format!("Failed to request GitHub releases: {}", e))?
        .error_for_status()
        .map_err(|e| format!("GitHub releases request failed: {}", e))?
        .json()
        .map_err(|e| format!("Failed to decode GitHub releases: {}", e))
}

/// Every release that ships a binary this build can actually install, newest
/// first. Releases without a signed asset for this platform are left out rather than
/// offered as a dead end.
fn releases_to_options(
    releases: Vec<GithubRelease>,
    current: VersionParts,
    platform: UpdatePlatform,
) -> Vec<ReleaseOption> {
    let mut options: Vec<(VersionParts, ReleaseOption)> = releases
        .into_iter()
        .filter_map(|release| {
            let version = parse_version(&release.tag_name)?;
            if version < OLDEST_SELECTABLE {
                return None;
            }
            let asset = select_update_asset_for(&release.assets, version, platform)?;
            signature_asset(&release.assets, asset)?;
            Some((
                version,
                ReleaseOption {
                    version: version.to_string(),
                    tag_name: release.tag_name.clone(),
                    release_url: release.html_url.clone(),
                    asset_name: asset.name.clone(),
                    asset_size: asset.size,
                    is_current: version == current,
                },
            ))
        })
        .collect();

    options.sort_by(|(left, _), (right, _)| right.cmp(left));
    options.dedup_by(|(left, _), (right, _)| left == right);
    options.into_iter().map(|(_, option)| option).collect()
}

pub fn list_available_releases() -> Result<Vec<ReleaseOption>, String> {
    let current = parse_version(CURRENT_VERSION)
        .ok_or_else(|| format!("Current app version is invalid: {}", CURRENT_VERSION))?;
    let releases = fetch_releases(&http_client()?)?;

    Ok(releases_to_options(
        releases,
        current,
        UpdatePlatform::current(),
    ))
}

/// Installs a specific release, which may be older than or identical to the one
/// running - the picker deliberately allows both.
pub fn install_release(tag: &str) -> Result<(), String> {
    let releases = fetch_releases(&http_client()?)?;
    let platform = UpdatePlatform::current();

    let release = releases
        .into_iter()
        .find(|release| release.tag_name.eq_ignore_ascii_case(tag))
        .ok_or_else(|| format!("Release {} was not found.", tag))?;

    let version = parse_version(&release.tag_name)
        .ok_or_else(|| format!("Release tag is not a version: {}", release.tag_name))?;
    if version < OLDEST_SELECTABLE {
        return Err(format!(
            "Release {} is older than v{}, which is the oldest version this app can roll back to.",
            release.tag_name, OLDEST_SELECTABLE
        ));
    }
    let asset = select_update_asset_for(&release.assets, version, platform).ok_or_else(|| {
        format!(
            "Release {} has no {} download.",
            release.tag_name,
            platform.label()
        )
    })?;
    let signature = signature_asset(&release.assets, asset)
        .ok_or_else(|| format!("Release {} is not signed.", release.tag_name))?;

    install_and_restart(&ReleaseUpdate {
        current_version: CURRENT_VERSION.to_string(),
        latest_version: version.to_string(),
        tag_name: release.tag_name.clone(),
        release_url: release.html_url.clone(),
        asset_name: asset.name.clone(),
        asset_size: asset.size,
        download_url: asset.browser_download_url.clone(),
        signature_url: signature.browser_download_url.clone(),
    })
}

fn select_update_asset(
    assets: &[GithubAsset],
    latest_version: VersionParts,
) -> Option<&GithubAsset> {
    select_update_asset_for(assets, latest_version, UpdatePlatform::current())
}

fn select_update_asset_for(
    assets: &[GithubAsset],
    latest_version: VersionParts,
    platform: UpdatePlatform,
) -> Option<&GithubAsset> {
    let stable = platform.stable_asset();
    let versioned = platform.versioned_asset(latest_version);

    assets
        .iter()
        .find(|asset| asset.name.eq_ignore_ascii_case(&stable))
        .or_else(|| {
            // Legacy Windows releases published a bare KBQV.exe.
            if platform != UpdatePlatform::Windows {
                return None;
            }
            assets
                .iter()
                .find(|asset| asset.name.eq_ignore_ascii_case("KBQV.exe"))
        })
        .or_else(|| {
            assets
                .iter()
                .find(|asset| asset.name.eq_ignore_ascii_case(&versioned))
        })
        .or_else(|| assets.iter().find(|asset| platform.matches(&asset.name)))
}

/// The detached signature published next to `asset`.
fn signature_asset<'a>(assets: &'a [GithubAsset], asset: &GithubAsset) -> Option<&'a GithubAsset> {
    let name = format!("{}{}", asset.name, SIGNATURE_SUFFIX);
    assets
        .iter()
        .find(|candidate| candidate.name.eq_ignore_ascii_case(&name))
}

/// The base64 key line of a minisign public key file, or `None` for the
/// placeholder that ships until a key has been created.
fn signing_key(key_file: &str) -> Option<&str> {
    key_file
        .lines()
        .map(str::trim)
        .find(|line| !line.is_empty() && !line.starts_with("untrusted comment:"))
}

/// Accepts `data` only if it was signed for exactly this version and file name.
/// Both are part of the signed comment, so an older build or another platform's
/// binary cannot be passed off as the requested one.
fn verify_update(
    key_file: &str,
    data: &[u8],
    signature: &str,
    version: &str,
    asset_name: &str,
) -> Result<(), String> {
    let key = signing_key(key_file)
        .ok_or_else(|| "This build has no update signing key, so it cannot update.".to_string())?;
    let key = PublicKey::from_base64(key)
        .map_err(|e| format!("The built-in update signing key is invalid: {}", e))?;
    let signature = Signature::decode(signature)
        .map_err(|e| format!("The signature of {} is unreadable: {}", asset_name, e))?;

    key.verify(data, &signature, false).map_err(|e| {
        format!(
            "{} failed signature verification and was not installed: {}",
            asset_name, e
        )
    })?;

    if signature.trusted_comment() != format!("KBQV {} {}", version, asset_name) {
        return Err(format!(
            "The signature of {} belongs to another version or file, so it was not installed.",
            asset_name
        ));
    }
    Ok(())
}

fn install_and_restart(update: &ReleaseUpdate) -> Result<(), String> {
    let current_exe = std::env::current_exe()
        .map_err(|e| format!("Failed to resolve current executable: {}", e))?;
    let downloaded_exe = download_update_asset(update)?;
    schedule_replace_and_restart(&downloaded_exe, &current_exe)?;
    std::process::exit(0);
}

fn download_update_asset(update: &ReleaseUpdate) -> Result<PathBuf, String> {
    let client = http_client()?;
    let bytes = client
        .get(&update.download_url)
        .send()
        .map_err(|e| format!("Failed to download {}: {}", update.asset_name, e))?
        .error_for_status()
        .map_err(|e| format!("Update asset download failed: {}", e))?
        .bytes()
        .map_err(|e| format!("Failed to read update asset: {}", e))?;

    if bytes.is_empty() {
        return Err(format!(
            "Downloaded update asset is empty: {}",
            update.asset_name
        ));
    }

    let signature = client
        .get(&update.signature_url)
        .send()
        .and_then(|response| response.error_for_status())
        .and_then(|response| response.text())
        .map_err(|e| {
            format!(
                "Failed to download the signature of {}: {}",
                update.asset_name, e
            )
        })?;
    verify_update(
        SIGNING_KEY_FILE,
        &bytes,
        &signature,
        &update.latest_version,
        &update.asset_name,
    )?;

    let staging_dir = create_staging_dir(&std::env::temp_dir(), &update.latest_version)?;

    let output = staging_dir.join(UpdatePlatform::current().staged_file_name());
    fs::write(&output, &bytes)
        .map_err(|e| format!("Failed to write {}: {}", output.display(), e))?;

    #[cfg(unix)]
    {
        use std::os::unix::fs::PermissionsExt;
        fs::set_permissions(&output, fs::Permissions::from_mode(0o755))
            .map_err(|e| format!("Failed to mark {} executable: {}", output.display(), e))?;
    }

    Ok(output)
}

/// The checked file waits here until this process has exited. The name is random and an
/// existing directory is refused, because on a shared /tmp another user could otherwise
/// prepare the directory and swap the file after the signature check.
fn create_staging_dir(parent: &Path, version: &str) -> Result<PathBuf, String> {
    let dir = parent.join(format!(
        "keyqueueviewer-update-{}-{}",
        version,
        crate::local_guard::random_hex(16)?
    ));
    #[allow(unused_mut)]
    let mut builder = fs::DirBuilder::new();
    #[cfg(unix)]
    {
        use std::os::unix::fs::DirBuilderExt;
        builder.mode(0o700);
    }
    builder
        .create(&dir)
        .map_err(|e| format!("Failed to create {}: {}", dir.display(), e))?;
    Ok(dir)
}

fn http_client() -> Result<Client, String> {
    Client::builder()
        .user_agent(USER_AGENT)
        .timeout(Duration::from_secs(30))
        .build()
        .map_err(|e| format!("Failed to create HTTP client: {}", e))
}

#[cfg(target_os = "windows")]
fn schedule_replace_and_restart(downloaded_exe: &Path, current_exe: &Path) -> Result<(), String> {
    const CREATE_NO_WINDOW: u32 = 0x08000000;

    let staging_dir = downloaded_exe
        .parent()
        .ok_or_else(|| "Downloaded update path has no parent directory".to_string())?;
    let current_dir = current_exe
        .parent()
        .ok_or_else(|| "Current executable path has no parent directory".to_string())?;
    let target_temp = current_exe.with_file_name(format!(
        "{}.new",
        current_exe
            .file_name()
            .ok_or_else(|| "Current executable path has no file name".to_string())?
            .to_string_lossy()
    ));
    let log_file = staging_dir.join("update.log");
    let script = format!(
        "$ErrorActionPreference = 'Stop'; \
         $log = {log}; \
         $targetTemp = {target_temp}; \
         function Write-UpdateLog([string]$message) {{ \
             Add-Content -LiteralPath $log -Value ((Get-Date -Format o) + ' ' + $message) -Encoding UTF8 -ErrorAction SilentlyContinue; \
         }} \
         try {{ \
             Write-UpdateLog 'Waiting for app process to exit.'; \
             Wait-Process -Id {pid} -ErrorAction SilentlyContinue; \
             Start-Sleep -Milliseconds 500; \
             $copied = $false; \
             for ($attempt = 1; $attempt -le 20; $attempt++) {{ \
                 try {{ \
                     Copy-Item -LiteralPath {downloaded} -Destination $targetTemp -Force -ErrorAction Stop; \
                     Move-Item -LiteralPath $targetTemp -Destination {current} -Force -ErrorAction Stop; \
                     $copied = $true; \
                     break; \
                 }} catch {{ \
                     Write-UpdateLog ('Copy attempt ' + $attempt + ' failed: ' + $_.Exception.Message); \
                     Start-Sleep -Milliseconds 500; \
                 }} \
             }} \
             if (-not $copied) {{ throw 'Failed to replace current executable.'; }} \
             Write-UpdateLog 'Starting updated app.'; \
             Start-Process -FilePath {current} -WorkingDirectory {current_dir}; \
             Start-Sleep -Seconds 2; \
             Remove-Item -LiteralPath $targetTemp -Force -ErrorAction SilentlyContinue; \
             Remove-Item -LiteralPath {downloaded} -Force -ErrorAction SilentlyContinue; \
             Remove-Item -LiteralPath {staging} -Recurse -Force -ErrorAction SilentlyContinue; \
         }} catch {{ \
             Remove-Item -LiteralPath $targetTemp -Force -ErrorAction SilentlyContinue; \
             Write-UpdateLog ('Update failed: ' + $_.Exception.Message); \
             exit 1; \
         }}",
        pid = std::process::id(),
        downloaded = powershell_literal(downloaded_exe),
        current = powershell_literal(current_exe),
        current_dir = powershell_literal(current_dir),
        target_temp = powershell_literal(&target_temp),
        staging = powershell_literal(staging_dir),
        log = powershell_literal(&log_file),
    );

    Command::new(crate::system_tool::path("powershell"))
        .args([
            "-NoProfile",
            "-ExecutionPolicy",
            "Bypass",
            "-Command",
            &script,
        ])
        .creation_flags(CREATE_NO_WINDOW)
        .spawn()
        .map_err(|e| format!("Failed to start updater process: {}", e))?;

    Ok(())
}

// macOS and Linux: wait for this process to exit, swap the binary, relaunch. The
// helper is reparented to init once we exit, so it outlives us.
#[cfg(not(target_os = "windows"))]
fn schedule_replace_and_restart(downloaded_exe: &Path, current_exe: &Path) -> Result<(), String> {
    let staging_dir = downloaded_exe
        .parent()
        .ok_or_else(|| "Downloaded update path has no parent directory".to_string())?;

    let script = format!(
        "while kill -0 {pid} 2>/dev/null; do sleep 0.2; done; \
         sleep 0.5; \
         if mv -f {downloaded} {current}; then \
             chmod +x {current}; \
             {current} >/dev/null 2>&1 & \
         fi; \
         rm -rf {staging}",
        pid = std::process::id(),
        downloaded = shell_literal(downloaded_exe),
        current = shell_literal(current_exe),
        staging = shell_literal(staging_dir),
    );

    Command::new("sh")
        .args(["-c", &script])
        .spawn()
        .map_err(|e| format!("Failed to start updater process: {}", e))?;

    Ok(())
}

#[cfg(not(target_os = "windows"))]
fn shell_literal(path: &Path) -> String {
    // POSIX single-quote escaping: close, insert an escaped quote, reopen.
    format!("'{}'", path.to_string_lossy().replace('\'', "'\\''"))
}

#[cfg(target_os = "windows")]
fn powershell_literal(path: &Path) -> String {
    let escaped = path.to_string_lossy().replace('\'', "''");
    format!("'{}'", escaped)
}

fn parse_version(value: &str) -> Option<VersionParts> {
    let trimmed = value.trim().trim_start_matches(['v', 'V']);
    let mut parts = trimmed.split(['.', '-']);
    let major = parts.next()?.parse().ok()?;
    let minor = parts.next().unwrap_or("0").parse().ok()?;
    let patch = parts.next().unwrap_or("0").parse().ok()?;
    Some(VersionParts {
        major,
        minor,
        patch,
    })
}

impl Ord for VersionParts {
    fn cmp(&self, other: &Self) -> Ordering {
        self.major
            .cmp(&other.major)
            .then_with(|| self.minor.cmp(&other.minor))
            .then_with(|| self.patch.cmp(&other.patch))
    }
}

impl PartialOrd for VersionParts {
    fn partial_cmp(&self, other: &Self) -> Option<Ordering> {
        Some(self.cmp(other))
    }
}

impl std::fmt::Display for VersionParts {
    fn fmt(&self, f: &mut std::fmt::Formatter<'_>) -> std::fmt::Result {
        write!(f, "{}.{}.{}", self.major, self.minor, self.patch)
    }
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn parses_tag_versions() {
        assert_eq!(parse_version("v1.2.3").unwrap().to_string(), "1.2.3");
        assert_eq!(parse_version("1.2").unwrap().to_string(), "1.2.0");
    }

    #[test]
    fn update_folder_is_new_private_and_unpredictable() {
        let parent = std::env::temp_dir();
        let first = create_staging_dir(&parent, "9.9.9").unwrap();
        let second = create_staging_dir(&parent, "9.9.9").unwrap();
        assert_ne!(first, second);
        // A folder that someone else prepared is refused, not reused.
        assert!(fs::DirBuilder::new().create(&first).is_err());
        #[cfg(unix)]
        {
            use std::os::unix::fs::PermissionsExt;
            let mode = fs::metadata(&first).unwrap().permissions().mode();
            assert_eq!(mode & 0o777, 0o700);
        }
        fs::remove_dir(&first).unwrap();
        fs::remove_dir(&second).unwrap();
    }

    #[test]
    fn compares_versions_numerically() {
        assert!(parse_version("v1.10.0") > parse_version("v1.2.9"));
    }

    #[test]
    fn selects_versioned_windows_exe_asset() {
        let assets = vec![
            GithubAsset {
                name: "KBQV-1.2.3-windows-x64.zip".to_string(),
                browser_download_url: "https://example.invalid/zip".to_string(),
                size: Some(1),
            },
            GithubAsset {
                name: "KBQV-1.2.3-windows-x64.exe".to_string(),
                browser_download_url: "https://example.invalid/exe".to_string(),
                size: Some(2),
            },
        ];

        let selected = select_update_asset_for(
            &assets,
            parse_version("v1.2.3").unwrap(),
            UpdatePlatform::Windows,
        )
        .unwrap();
        assert_eq!(selected.name, "KBQV-1.2.3-windows-x64.exe");
    }

    #[test]
    fn prefers_stable_windows_exe_asset_name() {
        let assets = vec![
            GithubAsset {
                name: "KBQV-1.2.3-windows-x64.exe".to_string(),
                browser_download_url: "https://example.invalid/versioned".to_string(),
                size: Some(1),
            },
            GithubAsset {
                name: "KBQV-windows-x64.exe".to_string(),
                browser_download_url: "https://example.invalid/stable".to_string(),
                size: Some(2),
            },
        ];

        let selected = select_update_asset_for(
            &assets,
            parse_version("v1.2.3").unwrap(),
            UpdatePlatform::Windows,
        )
        .unwrap();
        assert_eq!(selected.name, "KBQV-windows-x64.exe");
    }

    fn release_assets() -> Vec<GithubAsset> {
        [
            "KBQV-windows-x64.exe",
            "KBQV-windows-x64.zip",
            "KBQV-linux-x64",
            "KBQV-linux-x64.tar.gz",
            "KBQV-macos-arm64",
            "KBQV-macos-arm64.zip",
            "KBQV-macos-x64",
            "KBQV-macos-x64.zip",
        ]
        .into_iter()
        .map(|name| GithubAsset {
            name: name.to_string(),
            browser_download_url: format!("https://example.invalid/{}", name),
            size: Some(1),
        })
        .collect()
    }

    #[test]
    fn picks_the_binary_for_each_platform() {
        let assets = release_assets();
        let version = parse_version("v1.2.3").unwrap();

        for (platform, expected) in [
            (UpdatePlatform::Windows, "KBQV-windows-x64.exe"),
            (UpdatePlatform::Linux, "KBQV-linux-x64"),
            (UpdatePlatform::MacOs { arm: true }, "KBQV-macos-arm64"),
            (UpdatePlatform::MacOs { arm: false }, "KBQV-macos-x64"),
        ] {
            let selected = select_update_asset_for(&assets, version, platform).unwrap();
            assert_eq!(selected.name, expected, "for {:?}", platform);
        }
    }

    #[test]
    fn falls_back_to_the_versioned_name_per_platform() {
        let assets: Vec<GithubAsset> = [
            "KBQV-1.2.3-linux-x64",
            "KBQV-1.2.3-macos-arm64",
            "KBQV-1.2.3-windows-x64.exe",
        ]
        .into_iter()
        .map(|name| GithubAsset {
            name: name.to_string(),
            browser_download_url: "https://example.invalid/asset".to_string(),
            size: Some(1),
        })
        .collect();
        let version = parse_version("v1.2.3").unwrap();

        assert_eq!(
            select_update_asset_for(&assets, version, UpdatePlatform::Linux)
                .unwrap()
                .name,
            "KBQV-1.2.3-linux-x64"
        );
        assert_eq!(
            select_update_asset_for(&assets, version, UpdatePlatform::MacOs { arm: true })
                .unwrap()
                .name,
            "KBQV-1.2.3-macos-arm64"
        );
    }

    #[test]
    fn never_offers_an_archive_or_another_platform() {
        let assets: Vec<GithubAsset> = ["KBQV-linux-x64.tar.gz", "KBQV-windows-x64.exe"]
            .into_iter()
            .map(|name| GithubAsset {
                name: name.to_string(),
                browser_download_url: "https://example.invalid/asset".to_string(),
                size: Some(1),
            })
            .collect();
        let version = parse_version("v1.2.3").unwrap();

        assert!(select_update_asset_for(&assets, version, UpdatePlatform::Linux).is_none());
        assert!(
            select_update_asset_for(&assets, version, UpdatePlatform::MacOs { arm: true })
                .is_none()
        );
    }

    fn release(tag: &str, assets: &[&str]) -> GithubRelease {
        GithubRelease {
            tag_name: tag.to_string(),
            html_url: format!("https://example.invalid/{}", tag),
            assets: assets
                .iter()
                .map(|name| GithubAsset {
                    name: name.to_string(),
                    browser_download_url: format!("https://example.invalid/{}", name),
                    size: Some(10),
                })
                .collect(),
        }
    }

    /// A release where every file has its signature next to it.
    fn signed_release(tag: &str, assets: &[&str]) -> GithubRelease {
        let names: Vec<String> = assets
            .iter()
            .flat_map(|name| [name.to_string(), format!("{}{}", name, SIGNATURE_SUFFIX)])
            .collect();
        release(tag, &names.iter().map(String::as_str).collect::<Vec<_>>())
    }

    #[test]
    fn lists_newest_first_and_marks_the_running_version() {
        let releases = vec![
            signed_release("v1.1.10", &["KBQV-windows-x64.exe"]),
            signed_release("v1.2.0", &["KBQV-windows-x64.exe"]),
            signed_release("v1.1.8", &["KBQV-windows-x64.exe"]),
        ];

        let options = releases_to_options(
            releases,
            parse_version("1.1.8").unwrap(),
            UpdatePlatform::Windows,
        );

        let versions: Vec<&str> = options.iter().map(|o| o.version.as_str()).collect();
        assert_eq!(versions, ["1.2.0", "1.1.10", "1.1.8"]);
        assert!(options[2].is_current);
        assert!(!options[0].is_current);
    }

    #[test]
    fn never_offers_a_build_older_than_the_first_signed_release() {
        let releases = vec![
            signed_release("v1.1.9", &["KBQV-windows-x64.exe"]),
            signed_release("v1.1.8", &["KBQV-windows-x64.exe"]),
            signed_release("v1.1.7", &["KBQV-windows-x64.exe"]),
            signed_release("v1.0.4", &["KBQV-Portable-1.0.4.exe"]),
        ];

        let options = releases_to_options(
            releases,
            parse_version("1.1.8").unwrap(),
            UpdatePlatform::Windows,
        );

        let versions: Vec<&str> = options.iter().map(|o| o.version.as_str()).collect();
        assert_eq!(versions, ["1.1.9", "1.1.8"]);
    }

    #[test]
    fn skips_releases_without_a_binary_for_this_platform() {
        let releases = vec![
            signed_release("v2.0.0", &["KBQV-windows-x64.exe"]),
            signed_release("v1.9.0", &["KBQV-windows-x64.zip"]),
            signed_release("not-a-version", &["KBQV-linux-x64"]),
        ];

        let options = releases_to_options(
            releases,
            parse_version("2.0.0").unwrap(),
            UpdatePlatform::Linux,
        );

        // Only the Linux asset would qualify, and its tag is not a version.
        assert!(options.is_empty());
    }

    #[test]
    fn never_offers_an_unsigned_release() {
        let releases = vec![
            signed_release("v1.2.0", &["KBQV-windows-x64.exe"]),
            release("v1.3.0", &["KBQV-windows-x64.exe"]),
            // A signature for another file does not vouch for this one.
            release(
                "v1.4.0",
                &["KBQV-windows-x64.exe", "KBQV-linux-x64.minisig"],
            ),
        ];

        let options = releases_to_options(
            releases,
            parse_version("1.2.0").unwrap(),
            UpdatePlatform::Windows,
        );

        let versions: Vec<&str> = options.iter().map(|o| o.version.as_str()).collect();
        assert_eq!(versions, ["1.2.0"]);
    }

    #[test]
    fn signature_files_are_never_picked_as_the_binary() {
        let version = parse_version("v1.2.3").unwrap();
        for (platform, name) in [
            (UpdatePlatform::Windows, "KBQV-windows-x64.exe.minisig"),
            (UpdatePlatform::Linux, "KBQV-linux-x64.minisig"),
            (
                UpdatePlatform::MacOs { arm: true },
                "KBQV-macos-arm64.minisig",
            ),
        ] {
            let assets = release("v1.2.3", &[name]).assets;
            assert!(
                select_update_asset_for(&assets, version, platform).is_none(),
                "for {:?}",
                platform
            );
        }
    }

    // Made with the minisign CLI, the same tool the release workflow uses. The keys
    // were created for this test and thrown away.
    const TEST_KEY: &str = "untrusted comment: minisign public key CE4266CF14CBEEC7\nRWTH7ssUz2ZCzkvijHTAy3Act7ibtwYCw+VGkoo7zEkR1LL7VYARqI7o\n";
    const TEST_SIGNATURE: &str = "untrusted comment: test signature\nRUTH7ssUz2ZCzmjbNnPnRNyAAmkugzPVOwGJfENSmNDEd3YHEz9HnTxDorwfTJld1ebVIjtyta0832Jini75pzC9m/u8dgue6gw=\ntrusted comment: KBQV 1.2.0 KBQV-windows-x64.exe\nxJV095+L3W/oM5Jv3/iqilQj4d0BrPDIgqUUAOuhAUUwCdPw6iaLsCdeXqSxxqHsmXaa+bc+Jv8oJoC5klGxBg==\n";
    const OTHER_KEY_SIGNATURE: &str = "untrusted comment: test signature\nRUStge8GEsIIjc7UXpROTE4vuR1sGy6cTdiN2BOdXg9Qb7HC82kHf+b5ucWa2SClxRY6GZLUp727I1y8UaOzCJqWXQe0JEg5IwI=\ntrusted comment: KBQV 1.2.0 KBQV-windows-x64.exe\n/5TZfZS0elUsW6lb7twuOvvdGb6LGPE9GxOyWvaJhs02S7iyddN8QlNGnClPi6iAyXI7ynXTqq0v+jAqml2qBw==\n";
    const TEST_BINARY: &[u8] = b"keyviewer test binary";
    const TEST_ASSET: &str = "KBQV-windows-x64.exe";

    #[test]
    fn accepts_only_the_signed_bytes_version_and_file() {
        let check = |data: &[u8], version: &str, name: &str| {
            verify_update(TEST_KEY, data, TEST_SIGNATURE, version, name)
        };

        assert_eq!(check(TEST_BINARY, "1.2.0", TEST_ASSET), Ok(()));
        assert!(check(b"tampered", "1.2.0", TEST_ASSET).is_err());
        assert!(check(TEST_BINARY, "1.3.0", TEST_ASSET).is_err());
        assert!(check(TEST_BINARY, "1.2.0", "KBQV-linux-x64").is_err());
    }

    #[test]
    fn rejects_a_signature_from_another_key() {
        for signature in [OTHER_KEY_SIGNATURE, ""] {
            assert!(verify_update(TEST_KEY, TEST_BINARY, signature, "1.2.0", TEST_ASSET).is_err());
        }
    }

    #[test]
    fn the_embedded_key_is_one_the_release_workflow_can_sign_with() {
        // minisign 2 creates SLH-DSA keys by default, and the minisign on the release
        // runner cannot sign with those. "RW" is how every Ed25519 key starts.
        if let Some(key) = signing_key(SIGNING_KEY_FILE) {
            assert!(key.starts_with("RW"), "not an Ed25519 key: {}", key);
            assert!(PublicKey::from_base64(key).is_ok());
        }
    }

    #[test]
    fn a_placeholder_key_blocks_updates_instead_of_skipping_the_check() {
        let placeholder = "untrusted comment: not created yet\n";

        assert_eq!(signing_key(placeholder), None);
        assert!(verify_update(
            placeholder,
            TEST_BINARY,
            TEST_SIGNATURE,
            "1.2.0",
            TEST_ASSET
        )
        .is_err());
    }

    #[test]
    fn reaches_windows_builds_from_older_naming_schemes() {
        let version = parse_version("v1.0.4").unwrap();

        for name in ["KBQV-Portable-1.0.4.exe", "KeyQueueViewer.v1.0.3.exe"] {
            let assets = vec![GithubAsset {
                name: name.to_string(),
                browser_download_url: "https://example.invalid/a".to_string(),
                size: Some(1),
            }];
            assert_eq!(
                select_update_asset_for(&assets, version, UpdatePlatform::Windows)
                    .map(|a| a.name.as_str()),
                Some(name)
            );
            // The same file must never be offered to another platform.
            assert!(select_update_asset_for(&assets, version, UpdatePlatform::Linux).is_none());
        }
    }

    #[test]
    fn macos_arm_does_not_take_the_intel_binary() {
        let assets: Vec<GithubAsset> = ["KBQV-macos-x64"]
            .into_iter()
            .map(|name| GithubAsset {
                name: name.to_string(),
                browser_download_url: "https://example.invalid/asset".to_string(),
                size: Some(1),
            })
            .collect();
        let version = parse_version("v1.2.3").unwrap();

        assert!(
            select_update_asset_for(&assets, version, UpdatePlatform::MacOs { arm: true })
                .is_none()
        );
        assert_eq!(
            select_update_asset_for(&assets, version, UpdatePlatform::MacOs { arm: false })
                .unwrap()
                .name,
            "KBQV-macos-x64"
        );
    }
}
