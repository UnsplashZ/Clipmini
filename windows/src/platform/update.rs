//! GitHub release check, download/staging and helper-mode install over WinHTTP,
//! plus SHA-256 verification helpers.
//!
//! [`check`] is blocking (each page has separate WinHTTP timeouts)
//! and reports progress through [`UiEvent::UpdateStatus`]. [`spawn_check`]
//! runs it on a named worker thread so the UI never waits. Only the fixed
//! GitHub API endpoint is requested there; redirects are disabled and every
//! release asset URL must stay on an allowed HTTPS GitHub host. Update
//! downloads follow up to five manually validated HTTPS redirects, are checked
//! against the release's `SHA256SUMS.txt`, extracted from checked ZIP entries, and handed
//! to a copied helper process that swaps the install directory after the app
//! exits.

use std::collections::HashSet;
use std::ffi::{OsStr, OsString};
use std::fs;
use std::io::{BufReader, Read, Seek, Write};
use std::mem::size_of;
use std::os::windows::fs::MetadataExt;
use std::os::windows::process::CommandExt;
use std::path::{Path, PathBuf};
use std::process::{Command, Stdio};
use std::sync::atomic::{AtomicBool, AtomicU8, Ordering};
use std::sync::{Arc, Mutex};
use std::thread;
use std::time::{Duration, Instant};

use serde::Deserialize;
use sha2::{Digest, Sha256};
use windows::Win32::Foundation::{
    CloseHandle, ERROR_ACCESS_DENIED, ERROR_INSUFFICIENT_BUFFER, ERROR_INVALID_PARAMETER, HANDLE,
    HWND, LPARAM, WAIT_OBJECT_0, WAIT_TIMEOUT,
};
use windows::Win32::Networking::WinHttp::{
    INTERNET_DEFAULT_HTTPS_PORT, WINHTTP_ACCESS_TYPE_AUTOMATIC_PROXY, WINHTTP_FLAG_SECURE,
    WINHTTP_OPTION_REDIRECT_POLICY, WINHTTP_OPTION_REDIRECT_POLICY_NEVER,
    WINHTTP_QUERY_CONTENT_LENGTH, WINHTTP_QUERY_FLAG_NUMBER, WINHTTP_QUERY_FLAG_NUMBER64,
    WINHTTP_QUERY_LOCATION, WINHTTP_QUERY_STATUS_CODE, WinHttpCloseHandle, WinHttpConnect,
    WinHttpOpen, WinHttpOpenRequest, WinHttpQueryHeaders, WinHttpReadData, WinHttpReceiveResponse,
    WinHttpSendRequest, WinHttpSetOption, WinHttpSetTimeouts,
};
use windows::Win32::Storage::FileSystem::{MOVEFILE_DELAY_UNTIL_REBOOT, MoveFileExW};
use windows::Win32::System::Threading::{
    CREATE_NO_WINDOW, OpenProcess, PROCESS_NAME_WIN32, PROCESS_QUERY_LIMITED_INFORMATION,
    PROCESS_SYNCHRONIZE, QueryFullProcessImageNameW, WaitForSingleObject,
};
use windows::Win32::UI::WindowsAndMessaging::{
    EnumWindows, GetClassNameW, GetWindowThreadProcessId, MB_ICONERROR, MB_OK, MB_SETFOREGROUND,
    MessageBoxW,
};
use windows::core::{BOOL, PCWSTR, PWSTR};

use crate::events::{UiEvent, UiSender};
use crate::runtime::Runtime;

const RELEASE_DOWNLOAD_PREFIX: &str = "https://github.com/UnsplashZ/Clipmini/releases/download/";
const API_RELEASES_BASE: &str = "https://api.github.com/repos/UnsplashZ/Clipmini/releases";
const API_PER_PAGE: usize = 100;
const API_MAX_PAGES: usize = 10;
const USER_AGENT: &str = concat!("Clipmini/", env!("CARGO_PKG_VERSION"));
const MAX_BODY_BYTES: usize = 8 * 1024 * 1024;
const MAX_MANIFEST_BYTES: usize = 1024 * 1024;
const MAX_ASSET_BYTES: usize = 512 * 1024 * 1024;
const MAX_INITIAL_RESERVE_BYTES: usize = 4 * 1024 * 1024;
const MAX_REDIRECTS: usize = 5;
const DOWNLOAD_BUFFER_BYTES: usize = 64 * 1024;
const PARENT_WAIT_TIMEOUT_MS: u32 = 60_000;
const SWAP_RETRY_ATTEMPTS: usize = 60;
const SWAP_RETRY_DELAY: Duration = Duration::from_millis(150);
const CLEANUP_RETRY_ATTEMPTS: usize = 10;

/// A newer stable release, with the Windows asset this suite prefers.
#[derive(Clone, Debug, Eq, PartialEq)]
pub struct ReleaseInfo {
    pub tag: String,
    pub version: Version,
    pub download_url: Option<String>,
    pub download_name: Option<String>,
    pub setup_url: Option<String>,
    pub setup_name: Option<String>,
    pub checksums_url: Option<String>,
    /// A release published `SHA256SUMS.txt` through a host or link outside the
    /// allowlist. The release must not be downloaded automatically.
    pub invalid_checksums: bool,
}

/// Semantic version with the same rules as the macOS update checker: exactly
/// three decimal components, optional prerelease identifiers (dot-separated,
/// numeric identifiers have no leading zeroes), optional build metadata, and a
/// leading `v` is accepted on tags.
#[derive(Clone, Debug, Eq, Ord, PartialEq, PartialOrd)]
pub struct Version {
    core: [u64; 3],
    stage: Stage,
}

#[derive(Clone, Debug, Eq, Ord, PartialEq, PartialOrd)]
enum Stage {
    Preview(Vec<Identifier>),
    Stable,
}

#[derive(Clone, Debug, Eq, Ord, PartialEq, PartialOrd)]
enum Identifier {
    Numeric(usize, String),
    Text(String),
}

impl Version {
    pub fn parse(tag: &str) -> Option<Self> {
        let tag = tag.strip_prefix('v').unwrap_or(tag);
        let tag = match tag.split_once('+') {
            Some((tag, build)) => {
                let _ = identifiers(build)?;
                tag
            }
            None => tag,
        };
        let (core, stage) = match tag.split_once('-') {
            Some((core, prerelease)) => {
                let parts = identifiers(prerelease)?
                    .map(|part| {
                        if decimal(part) {
                            (!has_leading_zero(part))
                                .then(|| Identifier::Numeric(part.len(), part.to_owned()))
                        } else {
                            Some(Identifier::Text(part.to_owned()))
                        }
                    })
                    .collect::<Option<Vec<_>>>()?;
                (core, Stage::Preview(parts))
            }
            None => (tag, Stage::Stable),
        };
        let mut parts = core.split('.');
        let mut core = [0; 3];
        for number in &mut core {
            let part = parts.next()?;
            if !decimal(part) || has_leading_zero(part) {
                return None;
            }
            *number = part.parse().ok()?;
        }
        parts.next().is_none().then_some(Self { core, stage })
    }
}

impl std::fmt::Display for Version {
    fn fmt(&self, formatter: &mut std::fmt::Formatter<'_>) -> std::fmt::Result {
        write!(
            formatter,
            "{}.{}.{}",
            self.core[0], self.core[1], self.core[2]
        )?;
        if let Stage::Preview(parts) = &self.stage {
            write!(formatter, "-")?;
            for (index, part) in parts.iter().enumerate() {
                if index > 0 {
                    write!(formatter, ".")?;
                }
                match part {
                    Identifier::Numeric(_, text) | Identifier::Text(text) => {
                        write!(formatter, "{text}")?;
                    }
                }
            }
        }
        Ok(())
    }
}

fn identifiers(text: &str) -> Option<impl Iterator<Item = &str>> {
    text.split('.')
        .all(|part| {
            !part.is_empty()
                && part
                    .bytes()
                    .all(|byte| byte.is_ascii_alphanumeric() || byte == b'-')
        })
        .then(|| text.split('.'))
}

fn decimal(text: &str) -> bool {
    !text.is_empty() && text.bytes().all(|byte| byte.is_ascii_digit())
}

fn has_leading_zero(text: &str) -> bool {
    text.len() > 1 && text.starts_with('0')
}

/// The running application version (`CARGO_PKG_VERSION`).
pub fn installed_version() -> Version {
    Version::parse(env!("CARGO_PKG_VERSION")).expect("CARGO_PKG_VERSION is valid semver")
}

#[derive(Clone, Debug, Eq, PartialEq)]
pub enum UpdateCheckOutcome {
    UpToDate,
    Available(ReleaseInfo),
    Truncated {
        best: Option<ReleaseInfo>,
    },
    Failed {
        stage: &'static str,
        message: String,
    },
}

impl ReleaseInfo {
    pub fn release_page_url(&self) -> Option<String> {
        (Version::parse(&self.tag).as_ref() == Some(&self.version)).then(|| {
            format!(
                "https://github.com/UnsplashZ/Clipmini/releases/tag/{}",
                self.tag
            )
        })
    }
}

#[derive(Clone, Debug, Eq, PartialEq)]
pub enum UpdateMode {
    Automatic,
    Manual { reason: String },
}

#[derive(Clone, Debug, Eq, PartialEq)]
pub struct InstallProbe {
    pub mode: UpdateMode,
    pub legacy_uninstaller: bool,
}

#[derive(Clone, Copy, Debug, Eq, PartialEq)]
pub enum UpdateUiState {
    Idle,
    Checking,
    UpToDate,
    Probing,
    Installable,
    ManualAvailable,
    Downloading,
    Installing,
    Truncated,
    Failed,
}

impl UpdateUiState {
    /// Only use cached inputs here. A settings view can be recreated while
    /// the probe or an install is still running.
    pub fn derive(
        outcome: Option<&UpdateCheckOutcome>,
        probe: Option<&InstallProbe>,
        checking: bool,
        failed_install: bool,
    ) -> Self {
        match INSTALL_STATE.load(Ordering::Acquire) {
            DOWNLOADING | CANCELLED => return Self::Downloading,
            INSTALLING => return Self::Installing,
            _ if checking => return Self::Checking,
            _ => {}
        }
        match outcome {
            None => Self::Idle,
            Some(UpdateCheckOutcome::UpToDate) => Self::UpToDate,
            Some(UpdateCheckOutcome::Truncated { .. }) => Self::Truncated,
            Some(UpdateCheckOutcome::Failed { .. }) => Self::Failed,
            Some(UpdateCheckOutcome::Available(release)) => {
                if failed_install || release.failed_install() {
                    return Self::ManualAvailable;
                }
                match probe {
                    None => {
                        if plan_install(release, true).is_err() {
                            Self::ManualAvailable
                        } else {
                            Self::Probing
                        }
                    }
                    Some(probe) => {
                        if plan_install(release, probe.legacy_uninstaller).is_err() {
                            return Self::ManualAvailable;
                        }
                        match &probe.mode {
                            UpdateMode::Automatic => Self::Installable,
                            UpdateMode::Manual { .. } => Self::ManualAvailable,
                        }
                    }
                }
            }
        }
    }
}

// Session state belongs to the release, independent of the settings window.
static FAILED_INSTALL: std::sync::Mutex<Option<String>> = std::sync::Mutex::new(None);

impl ReleaseInfo {
    fn remember_failure(&self) {
        if INSTALL_STATE.load(Ordering::Acquire) != CANCELLED {
            *FAILED_INSTALL.lock().unwrap_or_else(|e| e.into_inner()) = Some(self.tag.clone());
        }
    }

    pub fn failed_install(&self) -> bool {
        FAILED_INSTALL
            .lock()
            .unwrap_or_else(|e| e.into_inner())
            .as_ref()
            == Some(&self.tag)
    }
}

fn check(runtime: Arc<Runtime>, running: &AtomicBool) {
    runtime
        .ui
        .send(UiEvent::UpdateStatus("Checking for updates…".into()));
    let result = check_for_updates();
    running.store(false, Ordering::SeqCst);
    runtime.ui.send(UiEvent::UpdateChecked(result));
}

/// Runs [`check`] on a background thread; concurrent calls collapse into one.
pub fn spawn_check(runtime: Arc<Runtime>) {
    static RUNNING: AtomicBool = AtomicBool::new(false);
    if RUNNING.swap(true, Ordering::SeqCst) {
        return;
    }
    let ui = runtime.ui.clone();
    let spawned = thread::Builder::new()
        .name("clipmini-update-check".into())
        .spawn(move || check(runtime, &RUNNING));
    if spawned.is_err() {
        check_spawn_failed(&RUNNING, &ui);
    }
}

fn check_spawn_failed(running: &AtomicBool, ui: &UiSender) {
    running.store(false, Ordering::SeqCst);
    ui.send(UiEvent::UpdateFailed(
        "Cannot start the update check.".into(),
    ));
}

const IDLE: u8 = 0;
const DOWNLOADING: u8 = 1;
const CANCELLED: u8 = 2;
const INSTALLING: u8 = 3;
static INSTALL_STATE: AtomicU8 = AtomicU8::new(IDLE);
static ACTIVE_REQUEST: RequestSlot = Mutex::new(None);

pub fn can_cancel_install() -> bool {
    INSTALL_STATE.load(Ordering::SeqCst) == DOWNLOADING
}

/// A successful cancellation prevents helper launch, including during extraction.
pub fn cancel_install() -> bool {
    let cancelled = INSTALL_STATE
        .compare_exchange(DOWNLOADING, CANCELLED, Ordering::SeqCst, Ordering::SeqCst)
        .is_ok();
    if cancelled {
        let _ = cancel_active_request_in(&ACTIVE_REQUEST);
    }
    cancelled
}

fn is_install_cancelled() -> bool {
    INSTALL_STATE.load(Ordering::SeqCst) == CANCELLED
}

fn begin_install(state: &AtomicU8) -> Result<(), String> {
    state
        .compare_exchange(DOWNLOADING, INSTALLING, Ordering::SeqCst, Ordering::SeqCst)
        .map(|_| ())
        .map_err(|_| "Update cancelled.".to_string())
}

fn check_cancelled() -> Result<(), String> {
    if INSTALL_STATE.load(Ordering::SeqCst) == CANCELLED {
        return Err("Update cancelled.".into());
    }
    Ok(())
}

/// Downloads, verifies and stages `release`, then starts the helper process
/// that swaps the install directory (or runs the silent installer for legacy
/// uninstallers) once Clipmini exits. Concurrent calls collapse into one, and
/// progress is reported through [`UiEvent::UpdateStatus`].
/// [`UiEvent::UpdateInstalled`] is sent only after the helper has been spawned
/// successfully.
pub fn spawn_install(runtime: Arc<Runtime>, release: ReleaseInfo) {
    spawn_install_task(runtime, move |worker| install(worker, release));
}

/// Fetches the release matching the currently installed version, verifies its
/// Windows installer against `SHA256SUMS.txt`, and upgrades a legacy
/// uninstaller in place.
pub fn spawn_repair_uninstaller(runtime: Arc<Runtime>) {
    spawn_install_task(runtime, repair_uninstaller);
}

fn spawn_install_task(
    runtime: Arc<Runtime>,
    work: impl FnOnce(Arc<Runtime>) -> Result<(), String> + Send + 'static,
) {
    if INSTALL_STATE
        .compare_exchange(IDLE, DOWNLOADING, Ordering::SeqCst, Ordering::SeqCst)
        .is_err()
    {
        return;
    }
    let worker_runtime = Arc::clone(&runtime);
    let spawned = thread::Builder::new()
        .name("clipmini-update-install".into())
        .spawn(move || {
            let result = work(Arc::clone(&worker_runtime));
            match result {
                Ok(()) => {
                    let _ = worker_runtime.ui.send(UiEvent::UpdateInstalled);
                }
                Err(message) => {
                    let previous = INSTALL_STATE.swap(IDLE, Ordering::SeqCst);
                    let message = if previous == CANCELLED {
                        "Update cancelled.".into()
                    } else {
                        message
                    };
                    worker_runtime.ui.send(UiEvent::UpdateFailed(message));
                }
            }
        });
    if spawned.is_err() {
        INSTALL_STATE.store(IDLE, Ordering::SeqCst);
        let _ = runtime.ui.send(UiEvent::UpdateFailed(
            "Cannot start the update installation.".into(),
        ));
    }
}

/// Blocking update download, verification, staging and helper launch.
///
/// The returned error is user-facing and never contains clipboard or history
/// data. Progress is reported through [`UiEvent::UpdateStatus`].
fn install(runtime: Arc<Runtime>, release: ReleaseInfo) -> Result<(), String> {
    let install_dir = verify_main_process()?;
    let is_legacy = legacy_uninstaller(&install_dir, registered_uninstaller());
    let plan = plan_install(&release, is_legacy)?;
    download_verify_and_stage(&runtime, &release, &plan)
}

fn repair_uninstaller(runtime: Arc<Runtime>) -> Result<(), String> {
    let install_dir = verify_main_process()?;
    if !legacy_uninstaller(&install_dir, registered_uninstaller()) {
        return Err("The uninstaller is already up to date.".into());
    }
    send_status(&runtime, "Checking for updates…");
    let current = installed_version();
    let url = format!("{API_RELEASES_BASE}/tags/v{current}");
    let bytes = http_get(
        &url,
        MAX_BODY_BYTES,
        Some("application/vnd.github+json"),
        Some(&ACTIVE_REQUEST),
        |_, _| check_cancelled(),
    )?;
    let body = String::from_utf8(bytes)
        .map_err(|_| "GitHub returned invalid UTF-8.".to_string())?;
    let release = parse_release_for_version(&body, &current)?;
    let plan = plan_repair(&release, true)?;
    download_verify_and_stage(&runtime, &release, &plan)
}

fn download_verify_and_stage(
    runtime: &Runtime,
    release: &ReleaseInfo,
    plan: &InstallPlan<'_>,
) -> Result<(), String> {
    send_status(runtime, "Downloading update…");
    let manifest_bytes = http_get(
        plan.checksums_url,
        MAX_MANIFEST_BYTES,
        Some("text/plain"),
        Some(&ACTIVE_REQUEST),
        |_, _| check_cancelled(),
    )?;
    let manifest = String::from_utf8(manifest_bytes)
        .map_err(|_| "The update checksum file is not valid UTF-8.".to_string())
        .inspect_err(|_| release.remember_failure())?;
    parse_sha256_manifest(&manifest, plan.download_name)
        .inspect_err(|_| release.remember_failure())?;

    let data_dir = clipmini_data_dir()
        .ok_or_else(|| "Cannot locate the Clipmini data directory.".to_string())?;
    prune_stale_staging_dirs(&data_dir, is_pid_alive);
    let staging_dir = absolute_path(&staging_dir_for(
        &release.version,
        std::process::id(),
        &data_dir,
    ))?;
    prepare_staging_dir(&staging_dir)?;

    let mut progress = ProgressReporter::default();
    let target = HttpTarget {
        url: plan.download_url,
        max_bytes: MAX_ASSET_BYTES,
        accept: Some("application/octet-stream"),
        cancel_slot: Some(&ACTIVE_REQUEST),
    };
    let result = match plan.kind {
        InstallKind::Zip => {
            let zip_path = staging_dir.join("update.zip");
            let actual_sha256 = http_download_to_file(&target, &zip_path, |downloaded, total| {
                if let Some(message) = progress.update(downloaded, total) {
                    send_status(runtime, &message);
                }
                check_cancelled()
            });
            actual_sha256.and_then(|digest| {
                check_cancelled()?;
                send_status(runtime, "Verifying update…");
                verify_sha256_digest(&digest, &manifest, plan.download_name)
                    .inspect_err(|_| release.remember_failure())?;
                send_status(runtime, "Extracting update…");
                stage_and_launch_from_file(runtime, &staging_dir, &zip_path, release)
            })
        }
        InstallKind::Installer => {
            let setup_path = staging_dir.join("setup.exe");
            let actual_sha256 =
                http_download_to_file(&target, &setup_path, |downloaded, total| {
                    if let Some(message) = progress.update(downloaded, total) {
                        send_status(runtime, &message);
                    }
                    check_cancelled()
                });
            actual_sha256.and_then(|digest| {
                check_cancelled()?;
                send_status(runtime, "Verifying update…");
                let verified_sha256 = verify_sha256_digest(&digest, &manifest, plan.download_name)
                    .inspect_err(|_| release.remember_failure())?;
                launch_staged_installer(runtime, &staging_dir, &setup_path, &verified_sha256)
            })
        }
    };
    if result.is_err() {
        cleanup_staging(&staging_dir);
    }
    result
}

#[derive(Clone, Copy, Debug, Eq, PartialEq)]
enum InstallKind {
    Zip,
    Installer,
}

struct InstallPlan<'a> {
    kind: InstallKind,
    download_url: &'a str,
    download_name: &'a str,
    checksums_url: &'a str,
}

fn plan_install(
    release: &ReleaseInfo,
    legacy_uninstaller: bool,
) -> Result<InstallPlan<'_>, &'static str> {
    plan_install_with_options(release, legacy_uninstaller, false)
}

fn plan_repair(
    release: &ReleaseInfo,
    legacy_uninstaller: bool,
) -> Result<InstallPlan<'_>, &'static str> {
    plan_install_with_options(release, legacy_uninstaller, true)
}

fn plan_install_with_options(
    release: &ReleaseInfo,
    legacy_uninstaller: bool,
    repair: bool,
) -> Result<InstallPlan<'_>, &'static str> {
    let current = installed_version();
    if release.version.stage != Stage::Stable
        || Version::parse(&release.tag).as_ref() != Some(&release.version)
    {
        return Err("This release is not a valid stable version of Clipmini.");
    }
    if repair {
        if !legacy_uninstaller {
            return Err("The uninstaller does not need repair.");
        }
        if release.version != current {
            return Err("Uninstaller repair requires the currently installed release.");
        }
    } else if release.version <= current {
        return Err("This release is not a newer version of Clipmini.");
    }
    if release.invalid_checksums {
        return Err("The update checksum manifest is missing or untrusted.");
    }
    let checksums_url = release
        .checksums_url
        .as_deref()
        .ok_or("This release has no trusted update checksums.")?;
    if !matches_asset_url(checksums_url, &release.tag, "SHA256SUMS.txt") {
        return Err("Update files must belong to the selected release.");
    }
    if legacy_uninstaller
        && let (Some(setup_url), Some(setup_name)) = (
            release.setup_url.as_deref(),
            release
                .setup_name
                .as_deref()
                .filter(|name| is_setup_asset_name(name)),
        )
    {
        if !matches_asset_url(setup_url, &release.tag, setup_name) {
            return Err("Update files must belong to the selected release.");
        }
        return Ok(InstallPlan {
            kind: InstallKind::Installer,
            download_url: setup_url,
            download_name: setup_name,
            checksums_url,
        });
    }
    if repair {
        return Err("This release has no trusted Windows installer download.");
    }
    let download_url = release
        .download_url
        .as_deref()
        .ok_or("This release has no trusted Windows update download.")?;
    let download_name = release
        .download_name
        .as_deref()
        .filter(|name| is_update_asset_name(name))
        .ok_or("This release does not include a Windows ZIP update.")?;
    if !matches_asset_url(download_url, &release.tag, download_name) {
        return Err("Update files must belong to the selected release.");
    }
    Ok(InstallPlan {
        kind: InstallKind::Zip,
        download_url,
        download_name,
        checksums_url,
    })
}

fn is_setup_asset_name(name: &str) -> bool {
    name.strip_prefix("Clipmini-")
        .and_then(|s| s.strip_suffix("-windows-x64-setup.exe"))
        .is_some_and(|label| !label.is_empty())
        && windows_x64_name(name)
}

fn is_sha256_hex(text: &str) -> bool {
    text.len() == 64 && text.bytes().all(|b| b.is_ascii_hexdigit())
}

fn is_update_asset_name(name: &str) -> bool {
    name.rsplit_once('.')
        .is_some_and(|(_, ext)| ext.eq_ignore_ascii_case("zip"))
        && windows_x64_name(name)
}

fn windows_x64_name(name: &str) -> bool {
    let lower = name.to_ascii_lowercase();
    let mut words = lower.split(['.', '_', '-']);
    lower
        .bytes()
        .all(|c| c.is_ascii_alphanumeric() || b"-_.+".contains(&c))
        && words.clone().any(|word| word == "windows")
        && words.any(|word| word == "x64")
        && ![
            "x86", "win32", "arm64", "aarch64", "macos", "darwin", "osx", "linux",
        ]
        .iter()
        .any(|token| lower.contains(token))
}

fn stage_and_launch_from_file(
    runtime: &Runtime,
    staging_dir: &Path,
    zip_path: &Path,
    release: &ReleaseInfo,
) -> Result<(), String> {
    let extract_dir = staging_dir.join("extracted");
    fs::create_dir_all(&extract_dir)
        .map_err(|error| format!("Cannot prepare the update extraction directory: {error}"))?;
    let file = fs::File::open(zip_path)
        .map_err(|error| format!("Cannot open the staged update archive: {error}"))?;
    extract_zip_reader(BufReader::new(file), &extract_dir)?;
    let _ = fs::remove_file(zip_path);
    let staged_app_dir = find_app_dir(&extract_dir)
        .ok_or_else(|| "The update archive does not contain clipmini.exe.".to_string())?;
    let staged_app_dir = absolute_path(&staged_app_dir)?;
    verify_payload(&staged_app_dir, &release.version)
        .inspect_err(|_| release.remember_failure())?;
    begin_install(&INSTALL_STATE)?;
    send_status(runtime, "Installing update…");
    launch_helper_with_mode(HelperMode::Zip, &staged_app_dir, staging_dir, None)
}

fn launch_staged_installer(
    runtime: &Runtime,
    staging_dir: &Path,
    setup_path: &Path,
    verified_sha256: &str,
) -> Result<(), String> {
    begin_install(&INSTALL_STATE)?;
    send_status(runtime, "Installing update…");
    launch_helper_with_mode(
        HelperMode::Installer,
        setup_path,
        staging_dir,
        Some(verified_sha256),
    )
}

fn prepare_staging_dir(staging_dir: &Path) -> Result<(), String> {
    let parent = staging_dir.parent().ok_or(MANUAL_UPDATE)?;
    let data = parent.parent().ok_or(MANUAL_UPDATE)?;
    verify_directory_tree(data.parent().ok_or(MANUAL_UPDATE)?)?;
    for path in [data, parent] {
        if !path.try_exists().map_err(|_| MANUAL_UPDATE)? {
            fs::create_dir(path).map_err(|error| error.to_string())?;
        }
        verify_directory_tree(path)?;
    }
    fs::create_dir(staging_dir)
        .map_err(|error| format!("Cannot create the update staging directory: {error}"))
}

const INSTALLER_FILES: &[&str] = &[
    "uninstall.ps1",
    "unins000.exe",
    "unins000.dat",
    "unins000.msg",
];
const LEGACY_MARKER: &str = ".clipmini-install-v1";

fn safe_zip_component(part: &str) -> bool {
    if part.is_empty()
        || part.ends_with(['.', ' '])
        || part.chars().any(char::is_control)
        || part.contains(['\\', ':', '*', '?', '"', '<', '>', '|'])
        || part.eq_ignore_ascii_case(INSTALL_MARKER)
        || part.eq_ignore_ascii_case(LEGACY_MARKER)
        || INSTALLER_FILES
            .iter()
            .any(|name| part.eq_ignore_ascii_case(name))
    {
        return false;
    }
    let base = part
        .split('.')
        .next()
        .unwrap()
        .trim_end()
        .to_ascii_uppercase();
    !matches!(
        base.as_str(),
        "CON" | "PRN" | "AUX" | "NUL" | "CONIN$" | "CONOUT$"
    ) && !base
        .strip_prefix("COM")
        .or_else(|| base.strip_prefix("LPT"))
        .is_some_and(|suffix| suffix.chars().count() == 1 && "0123456789¹²³".contains(suffix))
}

#[cfg(test)]
fn extract_zip(bytes: &[u8], destination: &Path) -> Result<(), String> {
    extract_zip_reader(std::io::Cursor::new(bytes), destination)
}

fn extract_zip_reader<R: Read + Seek>(reader: R, destination: &Path) -> Result<(), String> {
    const INVALID: &str = "The update archive is invalid or contains unsafe entries.";
    let mut zip = zip::ZipArchive::new(reader).map_err(|_| INVALID)?;
    if zip.is_empty() || zip.has_duplicate_names() {
        return Err(INVALID.into());
    }
    let mut remaining = MAX_ASSET_BYTES as u64;
    let mut names = HashSet::new();
    let mut paths = Vec::with_capacity(zip.len());
    for index in 0..zip.len() {
        let entry = zip.by_index_data(index).map_err(|_| INVALID)?;
        let raw = std::str::from_utf8(entry.name_raw()).map_err(|_| INVALID)?;
        let path = raw.strip_suffix('/').unwrap_or(raw);
        let attributes = entry.external_attributes();
        let kind = (attributes >> 16) & 0o170000;
        let directory = entry.is_dir();
        let expected_kind = if directory { 0o040000 } else { 0o100000 };
        if !path.split('/').all(safe_zip_component)
            || !names.insert(path.to_lowercase())
            || entry.encrypted() || entry.is_symlink()
            || attributes & 0x448 != 0 // reparse point, device or volume label
            || (attributes & 0x10 != 0 && !directory)
            || (kind != 0 && kind != expected_kind)
            || (directory && entry.size() != 0)
        {
            return Err(INVALID.into());
        }
        remaining = remaining
            .checked_sub(entry.size())
            .ok_or("The extracted update exceeds the size limit.")?;
        paths.push(destination.join(path));
    }
    for (index, path) in paths.into_iter().enumerate() {
        check_cancelled()?;
        let entry = zip.by_index(index).map_err(|_| INVALID)?;
        if entry.is_dir() {
            fs::create_dir_all(path).map_err(|_| INVALID)?;
            continue;
        }
        fs::create_dir_all(path.parent().ok_or(INVALID)?).map_err(|_| INVALID)?;
        let mut output = fs::File::create_new(path).map_err(|_| INVALID)?;
        let size = entry.size();
        if std::io::copy(&mut entry.take(size + 1), &mut output).map_err(|_| INVALID)? != size {
            return Err(INVALID.into());
        }
    }
    Ok(())
}

/// Finds `clipmini.exe` at the extraction root or in its single top-level
/// wrapper directory. Ambiguous or more deeply nested layouts are rejected.
fn find_app_dir(root: &Path) -> Option<PathBuf> {
    let mut found = root
        .join("clipmini.exe")
        .is_file()
        .then(|| root.to_path_buf());
    for entry in fs::read_dir(root).ok()? {
        let path = entry.ok()?.path();
        if path.is_dir() && path.join("clipmini.exe").is_file() {
            if found.is_some() {
                return None;
            }
            found = Some(path);
        }
    }
    found
}

const INSTALL_MARKER: &str = ".clipmini-install-v2";
const MANUAL_UPDATE: &str = "Cannot verify which files belong to Clipmini. Keep the original folder and reinstall manually in a dedicated folder.";

// Only files shipped by the installer or verified release may be replaced.
// Include empty directories and reject junctions before descending into them.
fn installation_inventory(root: &Path) -> std::io::Result<Vec<String>> {
    if fs::symlink_metadata(root)?.file_attributes() & 0x400 != 0 {
        return Err(std::io::Error::other(
            "Installation root is a reparse point",
        ));
    }
    let mut entries = Vec::new();
    let mut pending = vec![root.to_path_buf()];
    while let Some(dir) = pending.pop() {
        for entry in fs::read_dir(dir)? {
            let path = entry?.path();
            let metadata = fs::symlink_metadata(&path)?;
            if metadata.file_attributes() & 0x400 != 0 {
                return Err(std::io::Error::other(
                    "Installation contains a reparse point",
                ));
            }
            let name = path
                .strip_prefix(root)
                .unwrap()
                .to_str()
                .ok_or_else(|| std::io::Error::other("Invalid file name"))?
                .replace('\\', "/");
            if metadata.is_dir() {
                entries.push(format!("dir {name}"));
                pending.push(path);
            } else if !metadata.is_file() {
                return Err(std::io::Error::other("Unknown file type"));
            } else if name != INSTALL_MARKER {
                let mut file = fs::File::open(path)?;
                let mut digest = Sha256::new();
                std::io::copy(&mut file, &mut digest)?;
                entries.push(format!("{:x} {name}", digest.finalize()));
            }
        }
    }
    entries.sort();
    Ok(entries)
}

#[derive(Deserialize)]
struct Package {
    version: String,
    files: Vec<String>,
}

fn verify_payload(dir: &Path, version: &Version) -> Result<Vec<String>, String> {
    const INVALID: &str = "The staged update does not match the selected release.";
    let bytes = fs::read(dir.join("Clipmini-build.json")).map_err(|_| INVALID)?;
    let mut package: Package = serde_json::from_slice(&bytes).map_err(|_| INVALID)?;
    package
        .files
        .push(format!("{} Clipmini-build.json", sha256_hex(&bytes)));
    package.files.sort();
    if package.version != version.to_string()
        || !dir.join("clipmini.exe").is_file()
        || dir.join(INSTALL_MARKER).exists()
        || installation_inventory(dir).map_err(|_| INVALID)? != package.files
    {
        return Err(INVALID.into());
    }
    Ok(package.files)
}

fn verify_directory_tree(dir: &Path) -> Result<(), String> {
    if !dir.is_absolute()
        || dir
            .components()
            .any(|c| c == std::path::Component::ParentDir)
        || dir.ancestors().any(|path| {
            !fs::symlink_metadata(path)
                .is_ok_and(|meta| meta.is_dir() && meta.file_attributes() & 0x400 == 0)
        })
    {
        return Err(MANUAL_UPDATE.into());
    }
    Ok(())
}

fn read_inventory(dir: &Path) -> Result<Vec<String>, String> {
    verify_directory_tree(dir)?;
    if dir
        .join(LEGACY_MARKER)
        .try_exists()
        .map_err(|_| MANUAL_UPDATE)?
        || !dir.join("clipmini.exe").is_file()
    {
        return Err(MANUAL_UPDATE.into());
    }
    let manifest = fs::read_to_string(dir.join(INSTALL_MARKER)).map_err(|_| MANUAL_UPDATE)?;
    let mut expected: Vec<_> = manifest.lines().map(str::to_owned).collect();
    expected.sort();
    Ok(expected)
}

fn verified_inventory(dir: &Path) -> Result<Vec<String>, String> {
    let expected = read_inventory(dir)?;
    if installation_inventory(dir).map_err(|_| MANUAL_UPDATE)? != expected {
        return Err(MANUAL_UPDATE.into());
    }
    Ok(expected)
}

fn verify_install_dir(dir: &Path, dedicated: &Path) -> Result<Vec<String>, String> {
    verify_directory_tree(dir)?;
    verify_directory_tree(dedicated)?;
    if fs::canonicalize(dir).map_err(|_| MANUAL_UPDATE)?
        != fs::canonicalize(dedicated).map_err(|_| MANUAL_UPDATE)?
        || dir
            .components()
            .any(|part| part.as_os_str().eq_ignore_ascii_case(OsStr::new("target")))
    {
        return Err(MANUAL_UPDATE.into());
    }
    verified_inventory(dir)
}

fn verify_install_dir_and_ancestors(install_dir: &Path) -> Result<Vec<String>, String> {
    let data = clipmini_data_dir().ok_or(MANUAL_UPDATE)?;
    let local = data.parent().ok_or(MANUAL_UPDATE)?;
    if data.try_exists().map_err(|_| MANUAL_UPDATE)? {
        verify_directory_tree(&data)?;
        let data = fs::canonicalize(&data).map_err(|_| MANUAL_UPDATE)?;
        let install = fs::canonicalize(install_dir).map_err(|_| MANUAL_UPDATE)?;
        if data.starts_with(&install) || install.starts_with(&data) {
            return Err(MANUAL_UPDATE.into());
        }
    }
    verify_install_dir(install_dir, &local.join("Programs").join("Clipmini"))
}

fn is_clipmini_exe_name(name: &OsStr) -> bool {
    name.eq_ignore_ascii_case("clipmini.exe")
}

fn verify_main_process() -> Result<PathBuf, String> {
    let exe = std::env::current_exe().map_err(|_| MANUAL_UPDATE)?;
    let dir = exe.parent().ok_or(MANUAL_UPDATE)?;
    if !exe.file_name().is_some_and(is_clipmini_exe_name) || !dir.join(INSTALL_MARKER).is_file() {
        return Err("Portable copies require a manual update.".into());
    }
    verify_install_dir_and_ancestors(dir)?;
    Ok(dir.to_path_buf())
}

const UNINSTALL_KEY: &str = r"Software\Microsoft\Windows\CurrentVersion\Uninstall\{8D7E4E5A-3B4C-4F1D-9A2E-7C6B5D4E3F2A}}_is1";
const PS_UNINSTALL_KEY: &str = r"Software\Microsoft\Windows\CurrentVersion\Uninstall\Clipmini";

fn strip_verbatim_prefix(path: &Path) -> Option<PathBuf> {
    let text = path.to_str()?;
    if let Some(rest) = text.strip_prefix(r"\\?\") {
        if rest.starts_with(r"UNC\") {
            return None;
        }
        return Some(PathBuf::from(rest));
    }
    Some(path.to_path_buf())
}

fn update_registered_display_version(install_dir: &Path, version: &Version) {
    use std::os::windows::ffi::OsStringExt;
    use windows::Win32::Foundation::ERROR_SUCCESS;
    use windows::Win32::System::Registry::{
        HKEY_CURRENT_USER, REG_SZ, RRF_RT_REG_SZ, RegGetValueW, RegSetKeyValueW,
    };
    use windows::core::{HSTRING, w};

    let Ok(canonical_install) = fs::canonicalize(install_dir) else {
        return;
    };
    let display = wide(&version.to_string());
    for subkey in [UNINSTALL_KEY, PS_UNINSTALL_KEY] {
        let key = HSTRING::from(subkey);
        let mut size = 0u32;
        unsafe {
            if RegGetValueW(
                HKEY_CURRENT_USER,
                &key,
                w!("InstallLocation"),
                RRF_RT_REG_SZ,
                None,
                None,
                Some(&mut size),
            )
            .is_err()
                || !(4..=65536).contains(&size)
                || !size.is_multiple_of(2)
            {
                continue;
            }
            let mut buffer = vec![0u16; size as usize / 2];
            if RegGetValueW(
                HKEY_CURRENT_USER,
                &key,
                w!("InstallLocation"),
                RRF_RT_REG_SZ,
                None,
                Some(buffer.as_mut_ptr().cast()),
                Some(&mut size),
            )
            .is_err()
            {
                continue;
            }
            buffer.truncate(size as usize / 2);
            let Some(path_units) = buffer.strip_suffix(&[0]) else {
                continue;
            };
            if path_units.is_empty() || path_units.contains(&0) {
                continue;
            }
            let registered = PathBuf::from(OsString::from_wide(path_units));
            if !registered.is_absolute()
                || fs::canonicalize(&registered).ok().as_ref() != Some(&canonical_install)
            {
                continue;
            }
            let result = RegSetKeyValueW(
                HKEY_CURRENT_USER,
                &key,
                w!("DisplayVersion"),
                REG_SZ.0,
                Some(display.as_ptr().cast()),
                (display.len() * 2) as u32,
            );
            let _ = result == ERROR_SUCCESS;
        }
    }
}

fn registered_uninstaller() -> Option<(PathBuf, Option<u32>)> {
    use std::os::windows::ffi::OsStringExt;
    use windows::Win32::System::Registry::{
        HKEY_CURRENT_USER, RRF_RT_REG_DWORD, RRF_RT_REG_SZ, RegGetValueW,
    };
    use windows::core::{HSTRING, w};
    let key = HSTRING::from(UNINSTALL_KEY);
    let mut size = 0;
    unsafe {
        RegGetValueW(
            HKEY_CURRENT_USER,
            &key,
            w!("InstallLocation"),
            RRF_RT_REG_SZ,
            None,
            None,
            Some(&mut size),
        )
        .ok()
        .ok()?;
        if !(4..=65536).contains(&size) || size % 2 != 0 {
            return None;
        }
        let mut buffer = vec![0u16; size as usize / 2];
        RegGetValueW(
            HKEY_CURRENT_USER,
            &key,
            w!("InstallLocation"),
            RRF_RT_REG_SZ,
            None,
            Some(buffer.as_mut_ptr().cast()),
            Some(&mut size),
        )
        .ok()
        .ok()?;
        buffer.truncate(size as usize / 2);
        let path = buffer.strip_suffix(&[0])?;
        if path.is_empty() || path.contains(&0) {
            return None;
        }
        let mut value = 0u32;
        let mut len = size_of::<u32>() as u32;
        let ok = RegGetValueW(
            HKEY_CURRENT_USER,
            &key,
            w!("UninstallerProtected"),
            RRF_RT_REG_DWORD,
            None,
            Some((&mut value as *mut u32).cast()),
            Some(&mut len),
        )
        .is_ok();
        Some((
            PathBuf::from(OsString::from_wide(path)),
            (ok && len == 4).then_some(value),
        ))
    }
}

fn legacy_uninstaller(dir: &Path, registration: Option<(PathBuf, Option<u32>)>) -> bool {
    let script = dir.join("uninstall.ps1");
    if script.is_file() {
        // Only recognize the protected script shipped with this build.
        let trusted = include_str!("../../uninstall.ps1");
        if !fs::read_to_string(script).is_ok_and(|s| s.lines().eq(trusted.lines())) {
            return true;
        }
    }
    let matching = registration.filter(|(path, _)| {
        path.is_absolute()
            && fs::canonicalize(path).is_ok_and(|registered| {
                fs::canonicalize(dir).is_ok_and(|actual| registered == actual)
            })
    });
    (dir.join("unins000.exe").is_file() || matching.is_some())
        && !matches!(matching, Some((_, Some(1))))
}

/// Blocking inventory/hash and registration probe. Cache its result in the UI.
pub fn probe_installation() -> InstallProbe {
    let legacy_uninstaller = std::env::current_exe().ok().is_some_and(|exe| {
        exe.parent()
            .is_some_and(|dir| legacy_uninstaller(dir, registered_uninstaller()))
    });
    let mode = match verify_main_process() {
        Ok(_) => UpdateMode::Automatic,
        Err(reason) => UpdateMode::Manual { reason },
    };
    InstallProbe {
        mode,
        legacy_uninstaller,
    }
}

pub fn spawn_probe(done: impl FnOnce(InstallProbe) + Send + 'static) -> std::io::Result<()> {
    thread::Builder::new()
        .name("clipmini-update-probe".into())
        .spawn(move || done(probe_installation()))
        .map(|_| ())
}

fn launch_helper_with_mode(
    mode: HelperMode,
    staged_app_dir: &Path,
    staging_dir: &Path,
    expected_sha256: Option<&str>,
) -> Result<(), String> {
    let install_dir = verify_main_process()?;
    let current_exe = install_dir.join("clipmini.exe");
    let staging_dir = absolute_path(staging_dir)?;
    let helper_path = std::env::temp_dir().join(format!(
        "clipmini-updater-{}-{:016x}.exe",
        std::process::id(),
        helper_nonce()
    ));
    let mut source =
        fs::File::open(&current_exe).map_err(|error| format!("Cannot read Clipmini: {error}"))?;
    let mut helper = fs::File::create_new(&helper_path)
        .map_err(|error| format!("Cannot create the update helper: {error}"))?;
    let copied = std::io::copy(&mut source, &mut helper);
    drop(helper);
    copied.map_err(|error| {
        let _ = fs::remove_file(&helper_path);
        format!("Cannot prepare the update helper: {error}")
    })?;
    let mut command = Command::new(&helper_path);
    command
        .arg(mode.flag())
        .arg(std::process::id().to_string())
        .arg(&install_dir)
        .arg(staged_app_dir)
        .arg(&staging_dir)
        .arg(&helper_path);
    if mode == HelperMode::Installer {
        let Some(digest) = expected_sha256 else {
            let _ = fs::remove_file(&helper_path);
            return Err("Missing installer checksum for update helper.".into());
        };
        command.arg(digest);
    }
    command
        .current_dir(std::env::temp_dir())
        .stdin(Stdio::null())
        .stdout(Stdio::null())
        .stderr(Stdio::null())
        .creation_flags(CREATE_NO_WINDOW.0);
    match command.spawn() {
        Ok(_) => Ok(()),
        Err(error) => {
            let _ = fs::remove_file(&helper_path);
            Err(format!("Cannot start the update helper: {error}"))
        }
    }
}

fn helper_nonce() -> u64 {
    getrandom::u64().unwrap_or_else(|_| {
        std::time::SystemTime::now()
            .duration_since(std::time::UNIX_EPOCH)
            .map(|duration| duration.as_nanos() as u64)
            .unwrap_or(0)
            ^ (u64::from(std::process::id()) << 32)
    })
}

fn send_status(runtime: &Runtime, message: &str) {
    if !runtime.ui.send(UiEvent::UpdateStatus(message.to_string())) {
        cancel_install();
    }
}

fn clipmini_data_dir() -> Option<PathBuf> {
    // Only the Known Folder may authorize a destructive operation.
    crate::platform::storage::data_dir()
}

fn staging_dir_for_nonce(version: &Version, pid: u32, nonce: u64, data_dir: &Path) -> PathBuf {
    data_dir
        .join("updates")
        .join(format!("{version}-{pid}-{nonce:016x}"))
}

fn staging_dir_for(version: &Version, pid: u32, data_dir: &Path) -> PathBuf {
    staging_dir_for_nonce(version, pid, helper_nonce(), data_dir)
}

/// Parses `{version}-{pid}-{nonce:016x}` from a staging directory name.
fn parse_staging_dir_name(name: &str) -> Option<(Version, u32, u64)> {
    let (prefix, nonce_hex) = name.rsplit_once('-')?;
    if nonce_hex.len() != 16
        || !nonce_hex
            .bytes()
            .all(|b| b.is_ascii_digit() || (b'a'..=b'f').contains(&b))
    {
        return None;
    }
    let nonce = u64::from_str_radix(nonce_hex, 16).ok()?;
    let (version_str, pid_str) = prefix.rsplit_once('-')?;
    if pid_str.is_empty() || !pid_str.bytes().all(|b| b.is_ascii_digit()) {
        return None;
    }
    let pid = pid_str.parse::<u32>().ok()?;
    if pid == 0 {
        return None;
    }
    let version = Version::parse(version_str)?;
    Some((version, pid, nonce))
}

fn is_pid_alive(pid: u32) -> bool {
    if pid == 0 {
        return false;
    }
    if pid == std::process::id() {
        return true;
    }
    unsafe {
        match OpenProcess(PROCESS_SYNCHRONIZE, false, pid) {
            Ok(handle) => {
                let status = WaitForSingleObject(handle, 0);
                let _ = CloseHandle(handle);
                status == WAIT_TIMEOUT
            }
            Err(error) if error.code() == ERROR_INVALID_PARAMETER.to_hresult() => false,
            Err(_) => true,
        }
    }
}

fn prune_stale_staging_dirs(data_dir: &Path, is_alive: impl Fn(u32) -> bool) {
    let updates_dir = data_dir.join("updates");
    if !updates_dir.try_exists().unwrap_or(false) || verify_directory_tree(&updates_dir).is_err() {
        return;
    }
    let Ok(entries) = fs::read_dir(&updates_dir) else {
        return;
    };
    for entry in entries.flatten() {
        let path = entry.path();
        let Ok(meta) = fs::symlink_metadata(&path) else {
            continue;
        };
        if !meta.is_dir() || meta.file_attributes() & 0x400 != 0 {
            continue;
        }
        let Some(name) = entry.file_name().to_str().map(str::to_owned) else {
            continue;
        };
        let Some((_, pid, _)) = parse_staging_dir_name(&name) else {
            continue;
        };
        if !is_alive(pid) && verify_directory_tree(&path).is_ok() {
            remove_path_best_effort(&path, CLEANUP_RETRY_ATTEMPTS);
        }
    }
}

fn absolute_path(path: &Path) -> Result<PathBuf, String> {
    std::path::absolute(path).map_err(|error| format!("Cannot resolve the update path: {error}"))
}

#[derive(Default)]
struct ProgressReporter {
    last_percent: Option<u64>,
    last_mib: u64,
}

impl ProgressReporter {
    fn update(&mut self, downloaded: u64, total: Option<u64>) -> Option<String> {
        if let Some(total) = total.filter(|total| *total > 0) {
            let percent = downloaded.min(total).saturating_mul(100) / total;
            let report = match self.last_percent {
                None => true,
                Some(last) => percent >= 100 || percent >= last.saturating_add(2),
            };
            if report {
                self.last_percent = Some(percent);
                return Some(format!("Downloading update… {percent}%"));
            }
            None
        } else {
            let mib = downloaded / (1024 * 1024);
            if mib > self.last_mib {
                self.last_mib = mib;
                return Some(format!("Downloading update… {mib} MB"));
            }
            None
        }
    }
}

type CloseFn = fn(usize);
type RequestSlot = Mutex<Option<Arc<CloseOnceHandle>>>;

struct CloseOnceHandle {
    raw: Mutex<Option<usize>>,
    close: CloseFn,
}

impl CloseOnceHandle {
    fn new(handle: *mut core::ffi::c_void) -> Self {
        Self::with_closer(handle as usize, close_winhttp_raw)
    }

    fn with_closer(handle: usize, close: CloseFn) -> Self {
        Self {
            raw: Mutex::new(Some(handle)),
            close,
        }
    }

    fn close_once(&self) -> bool {
        let taken = self.raw.lock().unwrap_or_else(|e| e.into_inner()).take();
        if let Some(handle) = taken {
            (self.close)(handle);
            true
        } else {
            false
        }
    }
}

impl Drop for CloseOnceHandle {
    fn drop(&mut self) {
        let _ = self.close_once();
    }
}

fn close_winhttp_raw(handle: usize) {
    unsafe {
        let _ = WinHttpCloseHandle(handle as *mut core::ffi::c_void);
    }
}

fn cancel_active_request_in(slot: &RequestSlot) -> bool {
    let active = slot.lock().unwrap_or_else(|e| e.into_inner()).take();
    active.is_some_and(|handle| handle.close_once())
}

struct ActiveRequestGuard<'a> {
    slot: Option<&'a RequestSlot>,
    handle: Arc<CloseOnceHandle>,
    raw: *mut core::ffi::c_void,
}

impl<'a> ActiveRequestGuard<'a> {
    fn register(slot: Option<&'a RequestSlot>, raw: *mut core::ffi::c_void) -> Self {
        let handle = Arc::new(CloseOnceHandle::new(raw));
        if let Some(slot) = slot {
            *slot.lock().unwrap_or_else(|e| e.into_inner()) = Some(Arc::clone(&handle));
        }
        Self { slot, handle, raw }
    }
}

impl Drop for ActiveRequestGuard<'_> {
    fn drop(&mut self) {
        if let Some(slot) = self.slot {
            let mut guard = slot.lock().unwrap_or_else(|e| e.into_inner());
            if guard
                .as_ref()
                .is_some_and(|current| Arc::ptr_eq(current, &self.handle))
            {
                guard.take();
            }
        }
        let _ = self.handle.close_once();
    }
}

struct HttpTarget<'a> {
    url: &'a str,
    max_bytes: usize,
    accept: Option<&'a str>,
    cancel_slot: Option<&'static RequestSlot>,
}

/// Blocking HTTPS GET into memory with manual redirect handling. Only URLs
/// accepted by [`trusted_url`] are requested, each redirect target is
/// re-validated, initial reservation is capped, and the body is capped at
/// `max_bytes`.
fn http_get(
    url: &str,
    max_bytes: usize,
    accept: Option<&str>,
    cancel_slot: Option<&'static RequestSlot>,
    on_progress: impl FnMut(u64, Option<u64>) -> Result<(), String>,
) -> Result<Vec<u8>, String> {
    let target = HttpTarget {
        url,
        max_bytes,
        accept,
        cancel_slot,
    };
    let mut body = Vec::new();
    http_stream_get(
        &target,
        &mut body,
        |body, content_length| {
            if let Some(length) = content_length {
                let reserve = (length as usize)
                    .min(max_bytes)
                    .min(MAX_INITIAL_RESERVE_BYTES);
                body.try_reserve(reserve)
                    .map_err(|_| "Not enough memory for the update download.".to_string())?;
            }
            Ok(())
        },
        |body, chunk| {
            body.try_reserve(chunk.len())
                .map_err(|_| "Not enough memory for the update download.".to_string())?;
            body.extend_from_slice(chunk);
            Ok(())
        },
        on_progress,
    )?;
    Ok(body)
}

/// Streams a verified HTTPS GET response directly to `dest`, computing its
/// lowercase hex SHA-256 digest in a single pass.
fn http_download_to_file(
    target: &HttpTarget<'_>,
    dest: &Path,
    on_progress: impl FnMut(u64, Option<u64>) -> Result<(), String>,
) -> Result<String, String> {
    let mut file = fs::File::create_new(dest)
        .map_err(|error| format!("Cannot stage the update download: {error}"))?;
    let mut hasher = Sha256::new();
    let mut state = (&mut file, &mut hasher);
    let result = http_stream_get(
        target,
        &mut state,
        |_, _| Ok(()),
        |(file, hasher), chunk| {
            hasher.update(chunk);
            file.write_all(chunk)
                .map_err(|error| format!("Cannot write the update download: {error}"))
        },
        on_progress,
    );
    if let Err(error) = result {
        drop(file);
        let _ = fs::remove_file(dest);
        return Err(error);
    }
    file.flush()
        .map_err(|error| format!("Cannot finish writing the update download: {error}"))?;
    drop(file);
    Ok(digest_hex(hasher.finalize()))
}

fn http_stream_get<T>(
    target: &HttpTarget<'_>,
    state: &mut T,
    mut on_response: impl FnMut(&mut T, Option<u64>) -> Result<(), String>,
    mut on_chunk: impl FnMut(&mut T, &[u8]) -> Result<(), String>,
    mut on_progress: impl FnMut(u64, Option<u64>) -> Result<(), String>,
) -> Result<(u64, Option<u64>), String> {
    if !trusted_url(target.url) {
        return Err("The update URL is not a trusted HTTPS GitHub URL.".into());
    }
    let cancellable = target.cancel_slot.is_some();
    let map_err = |context: &str, error: &windows::core::Error| -> String {
        if cancellable && is_install_cancelled() {
            "Update cancelled.".into()
        } else {
            error_text(context, error)
        }
    };
    unsafe {
        let agent = wide(USER_AGENT);
        let session = WinHttpOpen(
            PCWSTR(agent.as_ptr()),
            WINHTTP_ACCESS_TYPE_AUTOMATIC_PROXY,
            PCWSTR::null(),
            PCWSTR::null(),
            0,
        );
        if session.is_null() {
            return Err(thread_error("Cannot start the update download"));
        }
        let session = InternetHandle(session);
        WinHttpSetTimeouts(session.0, 5_000, 15_000, 15_000, 30_000)
            .map_err(|error| map_err("Cannot configure the update download", &error))?;
        let policy = WINHTTP_OPTION_REDIRECT_POLICY_NEVER;
        let _ = WinHttpSetOption(
            Some(session.0 as *const _),
            WINHTTP_OPTION_REDIRECT_POLICY,
            Some(&policy.to_ne_bytes()),
        );

        let mut current = target.url.to_owned();
        for hop in 0..=MAX_REDIRECTS {
            on_progress(0, None)?;
            let (host, request_target) = parse_https_url(&current)
                .ok_or_else(|| "The update URL is not a trusted HTTPS GitHub URL.".to_string())?;
            let wide_host = wide(host);
            let connection = WinHttpConnect(
                session.0,
                PCWSTR(wide_host.as_ptr()),
                INTERNET_DEFAULT_HTTPS_PORT,
                0,
            );
            if connection.is_null() {
                if cancellable && is_install_cancelled() {
                    return Err("Update cancelled.".into());
                }
                return Err(thread_error("Cannot connect to the update server"));
            }
            let connection = InternetHandle(connection);
            let verb = wide("GET");
            let path = wide(&request_target);
            let request = WinHttpOpenRequest(
                connection.0,
                PCWSTR(verb.as_ptr()),
                PCWSTR(path.as_ptr()),
                PCWSTR::null(),
                PCWSTR::null(),
                std::ptr::null(),
                WINHTTP_FLAG_SECURE,
            );
            if request.is_null() {
                if cancellable && is_install_cancelled() {
                    return Err("Update cancelled.".into());
                }
                return Err(thread_error("Cannot create the update request"));
            }
            let request = ActiveRequestGuard::register(target.cancel_slot, request);
            on_progress(0, None)?;
            WinHttpSetOption(
                Some(request.raw as *const _),
                WINHTTP_OPTION_REDIRECT_POLICY,
                Some(&policy.to_ne_bytes()),
            )
            .map_err(|error| map_err("Cannot configure the update redirect policy", &error))?;

            let mut header_text = format!("User-Agent: {USER_AGENT}");
            if let Some(accept) = target.accept {
                header_text.push_str("\r\nAccept: ");
                header_text.push_str(accept);
            }
            let headers: Vec<u16> = header_text.encode_utf16().collect();
            on_progress(0, None)?;
            WinHttpSendRequest(request.raw, Some(&headers), None, 0, 0, 0)
                .map_err(|error| map_err("Cannot send the update request", &error))?;
            on_progress(0, None)?;
            WinHttpReceiveResponse(request.raw, std::ptr::null_mut())
                .map_err(|error| map_err("Cannot read the update server response", &error))?;

            let status = query_status(request.raw).map_err(|error| {
                if cancellable && is_install_cancelled() {
                    "Update cancelled.".into()
                } else {
                    error
                }
            })?;
            match status {
                200 => {
                    let content_length =
                        query_content_length(request.raw).filter(|length| *length > 0);
                    if let Some(length) = content_length
                        && length > target.max_bytes as u64
                    {
                        return Err("The update download is too large.".into());
                    }
                    on_response(state, content_length)?;
                    let mut buffer = vec![0u8; DOWNLOAD_BUFFER_BYTES];
                    let mut downloaded = 0u64;
                    loop {
                        let mut read = 0u32;
                        WinHttpReadData(
                            request.raw,
                            buffer.as_mut_ptr().cast(),
                            buffer.len() as u32,
                            &mut read,
                        )
                        .map_err(|error| map_err("Cannot read the update download", &error))?;
                        if read == 0 {
                            break;
                        }
                        let read = read as usize;
                        if downloaded.saturating_add(read as u64) > target.max_bytes as u64 {
                            return Err("The update download is too large.".into());
                        }
                        on_chunk(state, &buffer[..read])?;
                        downloaded = downloaded.saturating_add(read as u64);
                        on_progress(downloaded, content_length)?;
                    }
                    if downloaded == 0 {
                        return Err("The update server returned an empty response.".into());
                    }
                    if let Some(expected) = content_length
                        && downloaded != expected
                    {
                        return Err("The update download ended before completing.".into());
                    }
                    on_progress(downloaded, content_length)?;
                    return Ok((downloaded, content_length));
                }
                301 | 302 | 303 | 307 | 308 => {
                    if hop == MAX_REDIRECTS {
                        return Err("The update download redirected too many times.".into());
                    }
                    on_progress(0, None)?;
                    let location = query_location(request.raw).map_err(|error| {
                        if cancellable && is_install_cancelled() {
                            "Update cancelled.".into()
                        } else {
                            error
                        }
                    })?;
                    current = resolve_redirect(&current, &location)?;
                }
                403 | 429 => {
                    return Err("GitHub is rate limiting update downloads. Try again later.".into());
                }
                other => {
                    return Err(format!("The update server returned HTTP {other}."));
                }
            }
        }
        Err("The update download redirected too many times.".into())
    }
}

fn query_location(request: *mut core::ffi::c_void) -> Result<String, String> {
    let mut size = 0u32;
    let mut index = 0u32;
    unsafe {
        let _ = WinHttpQueryHeaders(
            request,
            WINHTTP_QUERY_LOCATION,
            PCWSTR::null(),
            None,
            &mut size,
            &mut index,
        );
        if size == 0 {
            return Err("The update server sent a redirect without a location.".into());
        }
        let mut buffer = vec![0u16; (size as usize).div_ceil(2)];
        let mut bytes = size;
        index = 0;
        WinHttpQueryHeaders(
            request,
            WINHTTP_QUERY_LOCATION,
            PCWSTR::null(),
            Some(buffer.as_mut_ptr().cast()),
            &mut bytes,
            &mut index,
        )
        .map_err(|error| error_text("Cannot read the update redirect", &error))?;
        let units = ((bytes as usize) / 2).min(buffer.len());
        let units = buffer[..units]
            .iter()
            .position(|&unit| unit == 0)
            .unwrap_or(units);
        String::from_utf16(&buffer[..units])
            .map_err(|_| "The update server sent an invalid redirect.".to_string())
    }
}

fn parse_https_url(url: &str) -> Option<(&str, String)> {
    if !trusted_url(url) {
        return None;
    }
    let (_, rest) = url.split_once("://")?;
    let authority_end = rest.find(['/', '?', '#']).unwrap_or(rest.len());
    let authority = &rest[..authority_end];
    let host = authority.strip_suffix(":443").unwrap_or(authority);
    if host.is_empty() {
        return None;
    }
    let remainder = &rest[authority_end..];
    let path = remainder.split('#').next().unwrap_or_default();
    let target = if path.is_empty() {
        "/".to_string()
    } else if path.starts_with('/') {
        path.to_string()
    } else if path.starts_with('?') {
        format!("/{path}")
    } else {
        return None;
    };
    Some((host, target))
}

fn resolve_redirect(current: &str, location: &str) -> Result<String, String> {
    let location = location.trim();
    if location.is_empty()
        || location.chars().any(|character| {
            character.is_whitespace() || character.is_control() || character == '\\'
        })
    {
        return Err("The update server sent an invalid redirect.".into());
    }
    let rest = current
        .split_once("://")
        .map(|(_, rest)| rest)
        .ok_or_else(|| "The update URL is invalid.".to_string())?;
    let authority_end = rest.find(['/', '?', '#']).unwrap_or(rest.len());
    let authority = &rest[..authority_end];
    let path = &rest[authority_end..];
    let origin = format!("https://{authority}");
    let resolved = if location.contains("://") {
        location.to_string()
    } else if let Some(rest) = location.strip_prefix("//") {
        format!("https://{rest}")
    } else if location.starts_with('/') {
        format!("{origin}{location}")
    } else if let Some(query) = location.strip_prefix('?') {
        let path = path.split('#').next().unwrap_or_default();
        let path = path.split('?').next().unwrap_or_default();
        format!("{origin}{path}?{query}")
    } else {
        let path = path.split('#').next().unwrap_or_default();
        let path = path.split('?').next().unwrap_or_default();
        let directory = match path.rfind('/') {
            Some(index) => &path[..=index],
            None => "/",
        };
        format!("{origin}{directory}{location}")
    };
    if !trusted_url(&resolved) {
        return Err("The update download redirected to an untrusted host.".into());
    }
    Ok(resolved)
}

/// Runs helper mode if the process was started with `--apply-update` or
/// `--apply-installer-update`. Returns `None` without side effects otherwise.
pub fn run_helper_if_requested() -> Option<i32> {
    let mut args = std::env::args_os();
    let _program = args.next();
    let flag = args.next()?;
    let mode = HelperMode::from_flag(flag.as_os_str())?;
    let Some(helper) = parse_helper_args(mode, args) else {
        return Some(2);
    };
    if !valid_helper_paths(&helper) {
        show_helper_error(MANUAL_UPDATE);
        return Some(2);
    }
    let result = match helper.mode {
        HelperMode::Zip => apply_update(&helper),
        HelperMode::Installer => apply_installer_update(&helper),
    };
    cleanup_staging(&helper.staging_dir);
    let code = match result {
        Ok(()) => 0,
        Err(message) => {
            show_helper_error(&format!("Clipmini update failed: {message}"));
            1
        }
    };
    // The failure dialog can outlive the cleanup delay while the executable is locked.
    schedule_self_delete(&helper.helper_exe_path);
    Some(code)
}

#[derive(Clone, Copy, Debug, Eq, PartialEq)]
enum HelperMode {
    Zip,
    Installer,
}

impl HelperMode {
    fn flag(self) -> &'static str {
        match self {
            Self::Zip => "--apply-update",
            Self::Installer => "--apply-installer-update",
        }
    }

    fn from_flag(flag: &OsStr) -> Option<Self> {
        if flag == OsStr::new("--apply-update") {
            Some(Self::Zip)
        } else if flag == OsStr::new("--apply-installer-update") {
            Some(Self::Installer)
        } else {
            None
        }
    }
}

struct HelperArgs {
    mode: HelperMode,
    parent_pid: u32,
    install_dir: PathBuf,
    staged_app_dir: PathBuf,
    staging_dir: PathBuf,
    helper_exe_path: PathBuf,
    expected_sha256: Option<String>,
}

fn parse_helper_args<I>(mode: HelperMode, mut args: I) -> Option<HelperArgs>
where
    I: Iterator<Item = OsString>,
{
    let pid_arg = args.next()?;
    let parent_pid = pid_arg.to_str()?.parse::<u32>().ok()?;
    if parent_pid == 0 {
        return None;
    }
    let install_dir = non_empty_path(args.next()?)?;
    let staged_app_dir = non_empty_path(args.next()?)?;
    let staging_dir = non_empty_path(args.next()?)?;
    let helper_exe_path = non_empty_path(args.next()?)?;
    let expected_sha256 = match mode {
        HelperMode::Zip => None,
        HelperMode::Installer => {
            let digest = args.next()?.into_string().ok()?;
            if !is_sha256_hex(&digest) {
                return None;
            }
            Some(digest)
        }
    };
    if args.next().is_some() {
        return None;
    }
    Some(HelperArgs {
        mode,
        parent_pid,
        install_dir,
        staged_app_dir,
        staging_dir,
        helper_exe_path,
        expected_sha256,
    })
}

fn non_empty_path(value: OsString) -> Option<PathBuf> {
    let path = PathBuf::from(value);
    (!path.as_os_str().is_empty()).then_some(path)
}

fn staged_version_and_nonce(helper: &HelperArgs) -> Option<(Version, u64)> {
    let name = helper.staging_dir.file_name()?.to_str()?;
    let (version, pid, nonce) = parse_staging_dir_name(name)?;
    (pid == helper.parent_pid).then_some((version, nonce))
}

fn staged_version(helper: &HelperArgs) -> Option<Version> {
    staged_version_and_nonce(helper).map(|(version, _)| version)
}

fn valid_helper_paths(helper: &HelperArgs) -> bool {
    let Some(data) = clipmini_data_dir() else {
        return false;
    };
    let Ok(exe) = std::env::current_exe() else {
        return false;
    };
    owns_staging(helper, &exe, &std::env::temp_dir(), &data)
}

fn owns_staging(helper: &HelperArgs, exe: &Path, temp: &Path, data: &Path) -> bool {
    let Some((version, nonce)) = staged_version_and_nonce(helper) else {
        return false;
    };
    let version_ok = match helper.mode {
        HelperMode::Zip => version > installed_version(),
        HelperMode::Installer => version >= installed_version(),
    };
    if version.stage != Stage::Stable || !version_ok {
        return false;
    }
    let prefix = format!("clipmini-updater-{}-", helper.parent_pid);
    let name_ok = exe
        .file_name()
        .and_then(OsStr::to_str)
        .map(str::to_ascii_lowercase)
        .and_then(|s| s.strip_prefix(&prefix).map(str::to_owned))
        .and_then(|s| s.strip_suffix(".exe").map(str::to_owned))
        .is_some_and(|s| s.len() == 16 && s.bytes().all(|b| b.is_ascii_hexdigit()));
    if !name_ok
        || !fs::symlink_metadata(exe).is_ok_and(|m| m.is_file() && m.file_attributes() & 0x400 == 0)
        || verify_directory_tree(&helper.staging_dir).is_err()
    {
        return false;
    }
    let (Ok(canon_helper), Ok(canon_exe), Ok(canon_temp), Ok(canon_staging), Ok(canon_expected)) = (
        fs::canonicalize(&helper.helper_exe_path),
        fs::canonicalize(exe),
        fs::canonicalize(temp),
        fs::canonicalize(&helper.staging_dir),
        fs::canonicalize(staging_dir_for_nonce(
            &version,
            helper.parent_pid,
            nonce,
            data,
        )),
    ) else {
        return false;
    };
    canon_helper == canon_exe
        && canon_exe.parent() == Some(canon_temp.as_path())
        && canon_staging == canon_expected
}

fn cleanup_staging(stage: &Path) {
    if let Some(parent) = stage.parent()
        && parent.file_name() == Some(OsStr::new("updates"))
        && verify_directory_tree(parent).is_ok()
    {
        if verify_directory_tree(stage).is_ok() {
            remove_path_best_effort(stage, CLEANUP_RETRY_ATTEMPTS);
        }
        let _ = fs::remove_dir(parent); // Never remove concurrent or unrelated updates.
    }
}

fn check_upgrade(
    dir: &Path,
    version: &Version,
    helper: &Path,
    inventory: &[String],
) -> Result<(), String> {
    check_upgrade_with_repair(dir, version, helper, inventory, false)
}

fn check_upgrade_with_repair(
    dir: &Path,
    version: &Version,
    helper: &Path,
    inventory: &[String],
    allow_repair: bool,
) -> Result<(), String> {
    let current = installed_version();
    if version.stage != Stage::Stable {
        return Err(MANUAL_UPDATE.into());
    }
    if allow_repair {
        if *version < current {
            return Err(MANUAL_UPDATE.into());
        }
    } else if *version <= current {
        return Err(MANUAL_UPDATE.into());
    }
    let build = dir.join("Clipmini-build.json");
    if build.try_exists().map_err(|_| MANUAL_UPDATE)? {
        let bytes = fs::read(build).map_err(|_| MANUAL_UPDATE)?;
        let package: Package = serde_json::from_slice(&bytes).map_err(|_| MANUAL_UPDATE)?;
        let installed = Version::parse(&package.version).ok_or(MANUAL_UPDATE)?;
        let blocked = if allow_repair {
            installed > *version
        } else {
            installed >= *version
        };
        if blocked {
            return Err("A newer or identical version is already installed.".into());
        }
    }
    // PowerShell installs may lack build metadata. The helper must be a copy
    // of the executable in the original, verified inventory in either case.
    let mut file = fs::File::open(helper).map_err(|_| MANUAL_UPDATE)?;
    let mut digest = Sha256::new();
    std::io::copy(&mut file, &mut digest).map_err(|_| MANUAL_UPDATE)?;
    if !inventory.contains(&format!("{:x} clipmini.exe", digest.finalize())) {
        return Err(MANUAL_UPDATE.into());
    }
    Ok(())
}

fn apply_installer_update(helper: &HelperArgs) -> Result<(), String> {
    let install_dir = absolute_path(&helper.install_dir)?;
    wait_for_process_exit(helper.parent_pid, &install_dir)?;
    let expected_setup = helper.staging_dir.join("setup.exe");
    if helper.staged_app_dir != expected_setup {
        return Err(MANUAL_UPDATE.into());
    }
    verify_directory_tree(&helper.staging_dir)?;
    let setup_meta = fs::symlink_metadata(&expected_setup).map_err(|_| MANUAL_UPDATE)?;
    if !setup_meta.is_file() || setup_meta.file_attributes() & 0x400 != 0 {
        return Err(MANUAL_UPDATE.into());
    }
    let staging_entries = fs::read_dir(&helper.staging_dir)
        .map_err(|_| MANUAL_UPDATE)?
        .collect::<Result<Vec<_>, _>>()
        .map_err(|_| MANUAL_UPDATE)?;
    if staging_entries.len() != 1
        || !staging_entries[0]
            .file_name()
            .eq_ignore_ascii_case("setup.exe")
    {
        return Err(MANUAL_UPDATE.into());
    }
    let version = staged_version(helper).ok_or(MANUAL_UPDATE)?;
    let original = verify_install_dir_and_ancestors(&install_dir)?;
    let is_legacy = legacy_uninstaller(&install_dir, registered_uninstaller());
    check_upgrade_with_repair(
        &install_dir,
        &version,
        &helper.helper_exe_path,
        &original,
        is_legacy,
    )?;
    let expected_sha256 = helper.expected_sha256.as_deref().ok_or(MANUAL_UPDATE)?;
    if !is_sha256_hex(expected_sha256) {
        return Err(MANUAL_UPDATE.into());
    }
    let mut setup_file = fs::File::open(&expected_setup).map_err(|_| MANUAL_UPDATE)?;
    let mut digest = Sha256::new();
    std::io::copy(&mut setup_file, &mut digest).map_err(|_| MANUAL_UPDATE)?;
    drop(setup_file);
    if !format!("{:x}", digest.finalize()).eq_ignore_ascii_case(expected_sha256) {
        return Err("The staged installer checksum does not match.".into());
    }
    let canonical_dir =
        strip_verbatim_prefix(&fs::canonicalize(&install_dir).map_err(|_| MANUAL_UPDATE)?)
            .ok_or(MANUAL_UPDATE)?;
    let canonical_text = canonical_dir.to_str().ok_or(MANUAL_UPDATE)?;
    if canonical_text.contains('"') {
        return Err(MANUAL_UPDATE.into());
    }
    let mut command = Command::new(&expected_setup);
    command
        .arg("/VERYSILENT")
        .arg("/SUPPRESSMSGBOXES")
        .arg("/NORESTART")
        .arg("/SP-")
        .raw_arg(format!("/DIR=\"{canonical_text}\""))
        .current_dir(&helper.staging_dir)
        .stdin(Stdio::null())
        .stdout(Stdio::null())
        .stderr(Stdio::null())
        .creation_flags(CREATE_NO_WINDOW.0);
    let status = command
        .status()
        .map_err(|error| format!("Cannot run the update installer: {error}"))?;
    if status.code() != Some(0) {
        if install_dir.join("clipmini.exe").is_file() {
            let _ = spawn_updated_app(&install_dir);
        }
        return Err(format!("The update installer exited with {status}."));
    }
    let registration = registered_uninstaller();
    let protected = registration.as_ref().is_some_and(|(path, value)| {
        *value == Some(1)
            && path.is_absolute()
            && fs::canonicalize(path).is_ok_and(|reg| {
                fs::canonicalize(&install_dir).is_ok_and(|actual| reg == actual)
            })
    });
    if !protected || !install_dir.join("clipmini.exe").is_file() {
        if install_dir.join("clipmini.exe").is_file() {
            let _ = spawn_updated_app(&install_dir);
        }
        return Err(
            "The installer completed, but the updated uninstaller could not be verified.".into(),
        );
    }
    spawn_updated_app(&install_dir)
}

fn write_sorted_manifest(dir: &Path, entries: &mut [String]) -> std::io::Result<()> {
    entries.sort();
    fs::write(dir.join(INSTALL_MARKER), entries.join("\n"))
}

fn apply_update(helper: &HelperArgs) -> Result<(), String> {
    let install_dir = absolute_path(&helper.install_dir)?;
    wait_for_process_exit(helper.parent_pid, &install_dir)?;
    let staged_app_dir = &helper.staged_app_dir;
    let extracted = helper.staging_dir.join("extracted");
    if staged_app_dir != &extracted && staged_app_dir.parent() != Some(&extracted) {
        return Err(MANUAL_UPDATE.into());
    }
    verify_directory_tree(staged_app_dir)?;
    let version = staged_version(helper).ok_or(MANUAL_UPDATE)?;
    let mut entries = verify_payload(staged_app_dir, &version)?;
    let original = verify_install_dir_and_ancestors(&install_dir)?;
    check_upgrade(&install_dir, &version, &helper.helper_exe_path, &original)?;
    // Portable ZIPs may omit installer/uninstaller assets referenced by the
    // Start menu and Windows Installed Apps registration. Retain whichever of
    // them exist in the verified installation.
    for name in INSTALLER_FILES.iter().copied().chain(["Clipmini.ico"]) {
        let source = install_dir.join(name);
        let destination = staged_app_dir.join(name);
        if source.try_exists().map_err(|_| MANUAL_UPDATE)?
            && !destination.try_exists().map_err(|_| MANUAL_UPDATE)?
        {
            fs::copy(source, &destination).map_err(|_| MANUAL_UPDATE)?;
            let bytes = fs::read(destination).map_err(|_| MANUAL_UPDATE)?;
            entries.push(format!("{} {name}", sha256_hex(&bytes)));
        }
    }
    write_sorted_manifest(staged_app_dir, &mut entries).map_err(|_| MANUAL_UPDATE)?;
    if verified_inventory(staged_app_dir)? != entries {
        return Err(MANUAL_UPDATE.into());
    }
    // `original` was just verified in full above; the swap loop re-checks the
    // manifest cheaply and re-hashes the moved backup before going live.
    let backup = match swap_install_dirs_inner(
        &install_dir,
        staged_app_dir,
        std::process::id(),
        &original,
        false,
    ) {
        Ok(backup) => backup,
        Err(error) => {
            if error.rolled_back && install_dir.join("clipmini.exe").is_file() {
                let _ = spawn_updated_app(&install_dir);
            }
            return Err(error.message);
        }
    };
    if let Err(message) = spawn_updated_app(&install_dir) {
        rollback(&install_dir, staged_app_dir, &backup, &original, &entries)
            .map_err(|error| format!("{message} {error}"))?;
        if install_dir.join("clipmini.exe").is_file() {
            let _ = spawn_updated_app(&install_dir);
        }
        return Err(message);
    }
    update_registered_display_version(&install_dir, &version);
    if !owns_install(&backup, &original) {
        return Err(backup_error(&backup));
    }
    remove_path_best_effort(&backup, CLEANUP_RETRY_ATTEMPTS);
    Ok(())
}

fn owns_install(dir: &Path, expected: &[String]) -> bool {
    verified_inventory(dir).is_ok_and(|actual| actual == expected)
}

fn backup_error(backup: &Path) -> String {
    format!("{MANUAL_UPDATE} Check the backup at {}.", backup.display())
}

fn rollback(
    install: &Path,
    stage: &Path,
    backup: &Path,
    original: &[String],
    updated: &[String],
) -> Result<(), String> {
    if !owns_install(backup, original) || !owns_install(install, updated) {
        return Err(backup_error(backup));
    }
    retry_rename_with_guard(install, stage, SWAP_RETRY_ATTEMPTS, SWAP_RETRY_DELAY, || {
        if read_inventory(install).ok().as_deref() != Some(updated) {
            return Err(backup_error(backup));
        }
        Ok(())
    })
    .map_err(|_| backup_error(backup))?;
    restore_backup(install, backup, original)
}

fn restore_backup(install: &Path, backup: &Path, original: &[String]) -> Result<(), String> {
    if install.try_exists().unwrap_or(true) || !owns_install(backup, original) {
        return Err(backup_error(backup));
    }
    retry_rename_with_guard(backup, install, SWAP_RETRY_ATTEMPTS, SWAP_RETRY_DELAY, || {
        if install.try_exists().unwrap_or(true)
            || read_inventory(backup).ok().as_deref() != Some(original)
        {
            return Err(backup_error(backup));
        }
        Ok(())
    })
    .map_err(|_| backup_error(backup))
}

fn retry_rename_with_guard<F>(
    from: &Path,
    to: &Path,
    attempts: usize,
    delay: Duration,
    mut guard: F,
) -> Result<(), String>
where
    F: FnMut() -> Result<(), String>,
{
    for attempt in 0..attempts.max(1) {
        guard()?;
        match fs::rename(from, to) {
            Ok(()) => return Ok(()),
            Err(error) if attempt + 1 >= attempts.max(1) => return Err(error.to_string()),
            Err(_) => thread::sleep(delay),
        }
    }
    Err("Rename retry exhausted.".into())
}

fn query_process_image_path(handle: HANDLE) -> Option<PathBuf> {
    let mut buf = vec![0u16; 1024];
    loop {
        let mut len = buf.len() as u32;
        let result = unsafe {
            QueryFullProcessImageNameW(
                handle,
                PROCESS_NAME_WIN32,
                PWSTR(buf.as_mut_ptr()),
                &mut len,
            )
        };
        match result {
            Ok(()) => {
                use std::os::windows::ffi::OsStringExt;
                return Some(PathBuf::from(OsString::from_wide(&buf[..len as usize])));
            }
            Err(error)
                if error.code() == ERROR_INSUFFICIENT_BUFFER.to_hresult() && buf.len() < 32_768 =>
            {
                buf.resize(buf.len() * 2, 0);
            }
            Err(_) => return None,
        }
    }
}

fn process_image_matches(image: &Path, expected_exe: &Path) -> bool {
    let norm = |path: &Path| {
        let resolved = fs::canonicalize(path).unwrap_or_else(|_| path.to_path_buf());
        strip_verbatim_prefix(&resolved)
            .unwrap_or(resolved)
            .to_string_lossy()
            .to_lowercase()
    };
    norm(image) == norm(expected_exe)
}

fn wait_for_process_exit(pid: u32, install_dir: &Path) -> Result<(), String> {
    let expected_exe = install_dir.join("clipmini.exe");
    unsafe {
        let handle = match OpenProcess(
            PROCESS_SYNCHRONIZE | PROCESS_QUERY_LIMITED_INFORMATION,
            false,
            pid,
        ) {
            Ok(handle) => handle,
            Err(error)
                if error.code() == ERROR_INVALID_PARAMETER.to_hresult()
                    || error.code() == ERROR_ACCESS_DENIED.to_hresult() =>
            {
                return Ok(());
            }
            Err(error) => return Err(error_text("Cannot wait for Clipmini to exit", &error)),
        };
        let Some(image) = query_process_image_path(handle) else {
            let _ = CloseHandle(handle);
            return Ok(());
        };
        if !process_image_matches(&image, &expected_exe) {
            let _ = CloseHandle(handle);
            return Ok(());
        }
        let wait = WaitForSingleObject(handle, PARENT_WAIT_TIMEOUT_MS);
        let _ = CloseHandle(handle);
        if wait == WAIT_OBJECT_0 {
            Ok(())
        } else if wait == WAIT_TIMEOUT {
            Err("Clipmini did not exit in time.".into())
        } else {
            Err("Cannot wait for Clipmini to exit.".into())
        }
    }
}

fn backup_path(install_dir: &Path, pid: u32) -> PathBuf {
    let trimmed = install_dir.to_string_lossy();
    let trimmed = trimmed.trim_end_matches(['\\', '/']);
    PathBuf::from(format!("{trimmed}.old-{pid}"))
}

#[derive(Debug)]
struct SwapError {
    message: String,
    rolled_back: bool,
}

impl SwapError {
    fn plain(message: impl Into<String>) -> Self {
        Self {
            message: message.into(),
            rolled_back: false,
        }
    }
}

#[cfg(test)]
fn swap_install_dirs(
    install_dir: &Path,
    staged_app_dir: &Path,
    pid: u32,
    original: &[String],
) -> Result<PathBuf, String> {
    swap_install_dirs_with_retry(
        install_dir,
        staged_app_dir,
        pid,
        original,
        true,
        3,
        Duration::from_millis(1),
    )
    .map_err(|error| error.message)
}

fn swap_install_dirs_inner(
    install_dir: &Path,
    staged_app_dir: &Path,
    pid: u32,
    original: &[String],
    verify_before_swap: bool,
) -> Result<PathBuf, SwapError> {
    swap_install_dirs_with_retry(
        install_dir,
        staged_app_dir,
        pid,
        original,
        verify_before_swap,
        SWAP_RETRY_ATTEMPTS,
        SWAP_RETRY_DELAY,
    )
}

fn swap_install_dirs_with_retry(
    install_dir: &Path,
    staged_app_dir: &Path,
    pid: u32,
    original: &[String],
    verify_before_swap: bool,
    attempts: usize,
    delay: Duration,
) -> Result<PathBuf, SwapError> {
    let backup = backup_path(install_dir, pid);
    if backup.try_exists().map_err(|_| SwapError::plain(MANUAL_UPDATE))? {
        return Err(SwapError::plain(
            "An earlier update backup exists. Keep it and replace Clipmini manually.",
        ));
    }
    if verify_before_swap && !owns_install(install_dir, original) {
        return Err(SwapError::plain(MANUAL_UPDATE));
    }
    let deadline = Instant::now() + delay * attempts.max(1) as u32;
    loop {
        // Avoid rehashing the full installation every retry tick. The moved
        // backup is verified in full before the new directory goes live.
        if read_inventory(install_dir).map_err(SwapError::plain)? != original {
            return Err(SwapError::plain(MANUAL_UPDATE));
        }
        match fs::rename(install_dir, &backup) {
            Ok(()) => break,
            Err(error) if Instant::now() >= deadline => {
                return Err(SwapError::plain(format!(
                    "Cannot replace the existing Clipmini install: {error}"
                )));
            }
            Err(_) => thread::sleep(delay),
        }
    }
    // Both paths live under LocalAppData. Refuse cross-volume moves instead
    // of copying into a partially populated destination.
    if !owns_install(&backup, original) {
        return Err(SwapError::plain(backup_error(&backup)));
    }
    let rename_result =
        retry_rename_with_guard(staged_app_dir, install_dir, attempts, delay, || {
            if install_dir.try_exists().unwrap_or(true) {
                Err(MANUAL_UPDATE.into())
            } else {
                Ok(())
            }
        });
    if let Err(error) = rename_result {
        restore_backup(install_dir, &backup, original).map_err(SwapError::plain)?;
        let message = if error == MANUAL_UPDATE {
            error
        } else {
            format!("Cannot move the staged update into place: {error}")
        };
        return Err(SwapError {
            message,
            rolled_back: true,
        });
    }
    Ok(backup)
}

fn is_app_running_from(install_dir: &Path) -> bool {
    let Ok(expected) = fs::canonicalize(install_dir.join("clipmini.exe")) else {
        return false;
    };
    struct Search {
        expected: PathBuf,
        found: bool,
    }
    unsafe extern "system" fn enum_proc(hwnd: HWND, lparam: LPARAM) -> BOOL {
        let search = unsafe { &mut *(lparam.0 as *mut Search) };
        let mut class_buf = [0u16; 64];
        let class_len = unsafe { GetClassNameW(hwnd, &mut class_buf) };
        if class_len <= 0 {
            return BOOL(1);
        }
        if String::from_utf16_lossy(&class_buf[..class_len as usize]) != "Clipmini.SingleInstance" {
            return BOOL(1);
        }
        let mut pid = 0u32;
        unsafe { GetWindowThreadProcessId(hwnd, Some(&mut pid)) };
        if pid == 0 {
            return BOOL(1);
        }
        if let Ok(handle) = unsafe { OpenProcess(PROCESS_QUERY_LIMITED_INFORMATION, false, pid) } {
            let mut buf = vec![0u16; 1024];
            let mut len = buf.len() as u32;
            let ok = unsafe {
                QueryFullProcessImageNameW(
                    handle,
                    PROCESS_NAME_WIN32,
                    PWSTR(buf.as_mut_ptr()),
                    &mut len,
                )
            }
            .is_ok();
            let _ = unsafe { CloseHandle(handle) };
            if ok {
                let image = String::from_utf16_lossy(&buf[..len as usize]);
                if fs::canonicalize(image).ok().as_ref() == Some(&search.expected) {
                    search.found = true;
                    return BOOL(0);
                }
            }
        }
        BOOL(1)
    }
    let mut search = Search {
        expected,
        found: false,
    };
    unsafe {
        let _ = EnumWindows(Some(enum_proc), LPARAM((&mut search as *mut Search) as isize));
    }
    search.found
}

fn spawn_updated_app(install_dir: &Path) -> Result<(), String> {
    let executable = install_dir.join("clipmini.exe");
    if !executable.is_file() {
        return Err("The updated Clipmini executable is missing.".into());
    }
    let mut child = Command::new(&executable)
        .current_dir(install_dir)
        .stdin(Stdio::null())
        .stdout(Stdio::null())
        .stderr(Stdio::null())
        .spawn()
        .map_err(|error| format!("Cannot start the updated Clipmini: {error}"))?;
    thread::sleep(Duration::from_secs(3));
    match child.try_wait() {
        Ok(None) => Ok(()),
        Ok(Some(status)) if status.success() && is_app_running_from(install_dir) => Ok(()),
        Ok(Some(status)) => Err(format!(
            "Updated Clipmini exited during startup ({status})."
        )),
        Err(error) => Err(format!("Cannot confirm updated Clipmini startup: {error}")),
    }
}

fn remove_path_best_effort(path: &Path, attempts: usize) {
    for attempt in 0..attempts {
        if !path.exists() {
            return;
        }
        let result = if path.is_dir() {
            fs::remove_dir_all(path)
        } else {
            fs::remove_file(path)
        };
        if result.is_ok() {
            return;
        }
        if attempt + 1 < attempts {
            thread::sleep(SWAP_RETRY_DELAY);
        }
    }
}

fn cleanup_command(path: &Path) -> Command {
    let root = std::env::var_os("SystemRoot").unwrap_or_else(|| OsString::from(r"C:\Windows"));
    let system = PathBuf::from(root).join("System32");
    let mut command = Command::new(system.join("cmd.exe"));
    // cmd.exe uses its own quoting rules. Keep the command literal and expand
    // the path only once, inside quotes, with delayed expansion disabled.
    command
        .current_dir(system)
        .args(["/D", "/V:OFF", "/C"])
        .raw_arg(r#"ping.exe 127.0.0.1 -n 3 >NUL & del /F /Q "%CLIPMINI_HELPER_PATH%""#)
        .env("CLIPMINI_HELPER_PATH", path)
        .stdin(Stdio::null())
        .stdout(Stdio::null())
        .stderr(Stdio::null())
        .creation_flags(CREATE_NO_WINDOW.0);
    command
}

fn schedule_self_delete(path: &Path) {
    if path.as_os_str().is_empty() {
        return;
    }
    // `MOVEFILE_DELAY_UNTIL_REBOOT` requires elevation and fails silently for
    // standard users; spawn a short detached cmd cleanup so the helper binary
    // does not accumulate in %TEMP%.
    let _ = cleanup_command(path).spawn();
    let wide_path = wide_os(path.as_os_str());
    unsafe {
        let _ = MoveFileExW(
            PCWSTR(wide_path.as_ptr()),
            PCWSTR::null(),
            MOVEFILE_DELAY_UNTIL_REBOOT,
        );
    }
}

fn show_helper_error(message: &str) {
    let text = wide(message);
    let caption = wide("Clipmini Update");
    unsafe {
        let _ = MessageBoxW(
            None,
            PCWSTR(text.as_ptr()),
            PCWSTR(caption.as_ptr()),
            MB_OK | MB_ICONERROR | MB_SETFOREGROUND,
        );
    }
}

fn wide_os(value: &OsStr) -> Vec<u16> {
    use std::os::windows::ffi::OsStrExt;
    value.encode_wide().chain(Some(0)).collect()
}

fn digest_hex(digest: impl AsRef<[u8]>) -> String {
    let bytes = digest.as_ref();
    let mut text = String::with_capacity(bytes.len() * 2);
    for byte in bytes {
        use std::fmt::Write as _;
        let _ = write!(text, "{byte:02x}");
    }
    text
}

/// Returns the lowercase hexadecimal SHA-256 digest of `bytes`.
pub fn sha256_hex(bytes: &[u8]) -> String {
    digest_hex(Sha256::digest(bytes))
}

fn parse_sha256_manifest<'a>(manifest: &'a str, file_name: &str) -> Result<&'a str, String> {
    let mut matched: Option<&str> = None;
    for line in manifest.lines() {
        if line.trim().is_empty() || line.starts_with('#') {
            continue;
        }
        let malformed = "The update checksum entry is malformed.";
        let (expected, suffix) = line.split_at_checked(64).ok_or(malformed)?;
        let name = suffix
            .strip_prefix("  ")
            .or_else(|| suffix.strip_prefix(" *"))
            .ok_or(malformed)?;
        if !expected.bytes().all(|byte| byte.is_ascii_hexdigit()) {
            return Err(malformed.into());
        }
        if name != file_name {
            continue;
        }
        if matched.is_some() {
            return Err("The update checksum manifest contains duplicate entries.".into());
        }
        matched = Some(expected);
    }
    matched.ok_or_else(|| format!("No SHA-256 entry for {file_name}."))
}

fn verify_sha256_digest(
    actual_hex: &str,
    manifest: &str,
    file_name: &str,
) -> Result<String, String> {
    let expected = parse_sha256_manifest(manifest, file_name)?;
    if expected.eq_ignore_ascii_case(actual_hex) {
        return Ok(actual_hex.to_ascii_lowercase());
    }
    Err("The update checksum does not match.".into())
}

/// Verifies `bytes` against the `file_name` entry of a `SHA256SUMS` manifest.
///
/// Accepts the standard `<hex>  <name>` layout, an optional `*` binary marker,
/// blank lines, and `#` comments. A missing entry or a malformed digest is an
/// error, never a silent success.
#[cfg(test)]
pub fn verify_sha256(bytes: &[u8], manifest: &str, file_name: &str) -> Result<(), String> {
    verify_sha256_digest(&sha256_hex(bytes), manifest, file_name).map(|_| ())
}

/// Blocking. Run on a worker when consuming the full outcome directly.
pub fn check_for_updates() -> UpdateCheckOutcome {
    scan_pages(&installed_version(), |page| {
        let url = format!("{API_RELEASES_BASE}?per_page={API_PER_PAGE}&page={page}");
        let bytes = http_get(
            &url,
            MAX_BODY_BYTES,
            Some("application/vnd.github+json"),
            None,
            |_, _| Ok(()),
        )?;
        String::from_utf8(bytes).map_err(|_| "GitHub returned invalid UTF-8.".into())
    })
}

fn scan_pages(
    installed: &Version,
    mut fetch: impl FnMut(usize) -> Result<String, String>,
) -> UpdateCheckOutcome {
    let mut best: Option<ReleaseInfo> = None;
    for page in 1..=API_MAX_PAGES {
        let body = match fetch(page) {
            Ok(body) => body,
            Err(message) => {
                return UpdateCheckOutcome::Failed {
                    stage: "fetch",
                    message,
                };
            }
        };
        let (candidate, count) = match parse_releases_page(&body, installed) {
            Ok(result) => result,
            Err(message) => {
                return UpdateCheckOutcome::Failed {
                    stage: "parse",
                    message,
                };
            }
        };
        if let Some(candidate) = candidate
            && best
                .as_ref()
                .is_none_or(|current| candidate.version > current.version)
        {
            best = Some(candidate);
        }
        if count < API_PER_PAGE {
            return best.map_or(UpdateCheckOutcome::UpToDate, UpdateCheckOutcome::Available);
        }
    }
    UpdateCheckOutcome::Truncated { best }
}

fn query_status(request: *mut core::ffi::c_void) -> Result<u32, String> {
    let mut status = 0u32;
    let mut length = size_of::<u32>() as u32;
    unsafe {
        WinHttpQueryHeaders(
            request,
            WINHTTP_QUERY_STATUS_CODE | WINHTTP_QUERY_FLAG_NUMBER,
            PCWSTR::null(),
            Some((&mut status as *mut u32).cast()),
            &mut length,
            std::ptr::null_mut(),
        )
        .map_err(|error| error_text("Cannot read the GitHub response status", &error))?;
    }
    Ok(status)
}

fn query_content_length(request: *mut core::ffi::c_void) -> Option<u64> {
    let mut length = 0u64;
    let mut size = size_of::<u64>() as u32;
    unsafe {
        WinHttpQueryHeaders(
            request,
            WINHTTP_QUERY_CONTENT_LENGTH | WINHTTP_QUERY_FLAG_NUMBER64,
            PCWSTR::null(),
            Some((&mut length as *mut u64).cast()),
            &mut size,
            std::ptr::null_mut(),
        )
        .ok()?;
    }
    Some(length)
}

#[derive(Deserialize)]
struct GithubRelease {
    tag_name: String,
    draft: bool,
    prerelease: bool,
    #[serde(default)]
    assets: Vec<GithubAsset>,
}

#[derive(Deserialize)]
struct GithubAsset {
    name: String,
    browser_download_url: String,
}

fn parse_releases_page(
    body: &str,
    installed: &Version,
) -> Result<(Option<ReleaseInfo>, usize), String> {
    let releases: Vec<GithubRelease> = serde_json::from_str(body)
        .map_err(|_| "GitHub returned an invalid release list.".to_string())?;
    let count = releases.len();
    let mut best: Option<ReleaseInfo> = None;
    for entry in releases {
        if entry.draft || entry.prerelease {
            continue;
        }
        let Some(version) = Version::parse(&entry.tag_name) else {
            continue;
        };
        if version.stage != Stage::Stable || version <= *installed {
            continue;
        }
        if best
            .as_ref()
            .is_none_or(|current| version > current.version)
            && let Some(candidate) = release_info(entry.tag_name, version, &entry.assets)
        {
            best = Some(candidate);
        }
    }
    Ok((best, count))
}

fn parse_release_for_version(body: &str, target: &Version) -> Result<ReleaseInfo, String> {
    let entry: GithubRelease = serde_json::from_str(body)
        .map_err(|_| "GitHub returned an invalid release.".to_string())?;
    if entry.draft || entry.prerelease {
        return Err("The matching release is not publicly available.".into());
    }
    let Some(version) = Version::parse(&entry.tag_name) else {
        return Err("The matching release has an invalid version tag.".into());
    };
    if version.stage != Stage::Stable || version != *target {
        return Err("The matching release does not match the installed version.".into());
    }
    release_info(entry.tag_name, version, &entry.assets)
        .ok_or_else(|| "The matching release does not include a Windows installer.".into())
}

fn release_info(tag: String, version: Version, assets: &[GithubAsset]) -> Option<ReleaseInfo> {
    if Version::parse(&tag).as_ref() != Some(&version) {
        return None;
    }
    let mut release = ReleaseInfo {
        tag,
        version,
        download_url: None,
        download_name: None,
        setup_url: None,
        setup_name: None,
        checksums_url: None,
        invalid_checksums: false,
    };
    let mut duplicate_zip = false;
    let mut duplicate_setup = false;
    for asset in assets {
        let url = &asset.browser_download_url;
        let trusted = matches_asset_url(url, &release.tag, &asset.name);
        if asset.name == "SHA256SUMS.txt" {
            if !trusted || release.checksums_url.is_some() {
                release.invalid_checksums = true;
            } else {
                release.checksums_url = Some(url.clone());
            }
        } else if trusted && is_update_asset_name(&asset.name) {
            if release.download_url.is_some() {
                duplicate_zip = true;
            } else {
                release.download_name = Some(asset.name.clone());
                release.download_url = Some(url.clone());
            }
        } else if trusted && is_setup_asset_name(&asset.name) {
            if release.setup_url.is_some() {
                duplicate_setup = true;
            } else {
                release.setup_name = Some(asset.name.clone());
                release.setup_url = Some(url.clone());
            }
        }
    }
    if duplicate_zip {
        release.download_name = None;
        release.download_url = None;
    }
    if duplicate_setup {
        release.setup_name = None;
        release.setup_url = None;
    }
    (release.setup_url.is_some() || release.download_url.is_some()).then_some(release)
}

// Callers validate the SemVer tag and restrict the asset name to a safe component.
fn matches_asset_url(url: &str, tag: &str, name: &str) -> bool {
    url.strip_prefix(RELEASE_DOWNLOAD_PREFIX)
        .and_then(|tail| tail.split_once('/'))
        == Some((tag, name))
}

/// Whether `url` is HTTPS and its host is one of the release-related GitHub
/// hosts. Userinfo, non-443 ports and backslashes are rejected.
fn trusted_url(url: &str) -> bool {
    let Some((scheme, rest)) = url.split_once("://") else {
        return false;
    };
    if !scheme.eq_ignore_ascii_case("https")
        || rest.is_empty()
        || rest.chars().any(|character| {
            character.is_whitespace() || character.is_control() || character == '\\'
        })
    {
        return false;
    }
    let authority = rest.split(['/', '?', '#']).next().unwrap_or_default();
    if authority.is_empty() || authority.contains('@') {
        return false;
    }
    let (host, port) = match authority.rsplit_once(':') {
        Some((host, port)) if !host.is_empty() && !host.contains(':') => (host, Some(port)),
        _ => (authority, None),
    };
    if port.is_some_and(|port| port != "443") {
        return false;
    }
    matches!(
        host.to_ascii_lowercase().as_str(),
        "github.com"
            | "api.github.com"
            | "objects.githubusercontent.com"
            | "release-assets.githubusercontent.com"
            | "github-releases.githubusercontent.com"
    )
}

struct InternetHandle(*mut core::ffi::c_void);

impl Drop for InternetHandle {
    fn drop(&mut self) {
        unsafe {
            let _ = WinHttpCloseHandle(self.0);
        }
    }
}

fn wide(value: &str) -> Vec<u16> {
    value.encode_utf16().chain(Some(0)).collect()
}

fn error_text(context: &str, error: &windows::core::Error) -> String {
    format!("{context}: {}", error.message())
}

fn thread_error(context: &str) -> String {
    let error = windows::core::Error::from_thread();
    if error.code().0 == 0 {
        format!("{context}.")
    } else {
        format!("{context}: {}", error.message())
    }
}

#[cfg(test)]
mod tests {
    use super::*;
    use std::ffi::OsString;
    use std::path::{Path, PathBuf};

    fn tagged(tag: &str) -> Version {
        Version::parse(tag).expect("valid version")
    }

    #[test]
    fn failed_check_spawn_releases_busy_and_completes_the_ui_request() {
        let (tx, rx) = std::sync::mpsc::channel();
        let running = AtomicBool::new(true);
        check_spawn_failed(&running, &UiSender::new(tx));
        assert!(!running.load(Ordering::SeqCst));
        assert!(matches!(rx.try_recv(), Ok(UiEvent::UpdateFailed(message)) if !message.is_empty()));
    }

    fn release_json(tag: &str, names: &[&str]) -> serde_json::Value {
        let assets: Vec<_> = names.iter().map(|name| serde_json::json!({
            "name": name, "browser_download_url": format!("{RELEASE_DOWNLOAD_PREFIX}{tag}/{name}")
        })).collect();
        serde_json::json!({"tag_name": tag, "draft": false, "prerelease": false, "assets": assets})
    }

    fn full_page(first: serde_json::Value) -> String {
        let mut page = vec![release_json("v0.0.1", &[]); API_PER_PAGE];
        page[0] = first;
        serde_json::to_string(&page).unwrap()
    }

    const ZIP: &str = "Clipmini-windows-x64.zip";
    const SUMS: &str = "SHA256SUMS.txt";

    #[test]
    fn requires_matching_windows_assets_and_stable_public_release() {
        let mut draft = release_json("v8.0.0", &[ZIP, SUMS]);
        draft["draft"] = true.into();
        let mut preview = release_json("v7.0.0", &[ZIP]);
        preview["prerelease"] = true.into();
        let mut cross_tag = release_json("v6.0.0", &[ZIP]);
        cross_tag["tag_name"] = "v9.0.0".into();
        let body = serde_json::json!([
            release_json("v2.0.0", &[ZIP, SUMS]),
            release_json("v3.0.0", &["Clipmini-macos-x64.zip", SUMS]),
            release_json(
                "v5.0.0",
                &[
                    "Clipmini-windows-x86.zip",
                    "Clipmini-x64.zip",
                    "windows-win32-x64.zip",
                    "windows-arm64-x64.zip",
                    "linux-windows-x64.zip",
                    "Clipmini-5.0.0-windows-x86-setup.exe",
                    "other-windows-x64-setup.exe"
                ]
            ),
            draft,
            preview,
            cross_tag
        ])
        .to_string();
        let (best, _) = parse_releases_page(&body, &tagged("1.0.0")).unwrap();
        assert_eq!(best.unwrap().tag, "v2.0.0");
        assert_eq!(
            scan_pages(&tagged("2.0.0"), |_| Ok(body.clone())),
            UpdateCheckOutcome::UpToDate
        );
    }

    #[test]
    fn later_page_wins_even_if_manual_only() {
        let page1 = full_page(release_json("v2.0.0", &[ZIP, SUMS]));
        let mut wrong_sums = release_json("v3.0.0", &[ZIP, SUMS]);
        wrong_sums["assets"][1]["browser_download_url"] =
            format!("{RELEASE_DOWNLOAD_PREFIX}v2.0.0/{SUMS}").into();
        let mut foreign = release_json("v3.0.0", &[ZIP, SUMS]);
        foreign["assets"][1]["browser_download_url"] = "https://example.com/SHA256SUMS.txt".into();
        for (entry, automatic) in [
            (release_json("v3.0.0", &[ZIP, SUMS]), true),
            (release_json("v3.0.0", &[ZIP]), false),
            (
                release_json("v3.0.0", &["Clipmini-3.0.0-windows-x64-setup.exe", SUMS]),
                false,
            ),
            (wrong_sums, false),
            (foreign, false),
        ] {
            let result = scan_pages(&tagged("1.0.0"), |page| {
                Ok(if page == 1 {
                    page1.clone()
                } else {
                    serde_json::json!([entry]).to_string()
                })
            });
            let UpdateCheckOutcome::Available(mut best) = result else {
                panic!("expected release")
            };
            assert_eq!(best.tag, "v3.0.0");
            assert_eq!(plan_install(&best, false).is_ok(), automatic);
            assert_eq!(
                best.release_page_url().unwrap(),
                "https://github.com/UnsplashZ/Clipmini/releases/tag/v3.0.0"
            );
            best.tag = "v3.0.0/../other".into();
            assert!(best.release_page_url().is_none());
        }
    }

    #[test]
    fn truncated_and_failed_pages_never_report_final_results() {
        for newer in [false, true] {
            let body = full_page(release_json(
                if newer { "v2.0.0" } else { "v1.0.0" },
                &[ZIP],
            ));
            let mut pages = 0;
            let outcome = scan_pages(&tagged("1.0.0"), |page| {
                pages = page;
                Ok(body.clone())
            });
            let UpdateCheckOutcome::Truncated { best } = outcome else {
                panic!("must truncate")
            };
            assert_eq!(pages, 10);
            assert_eq!(best.is_some(), newer);
            for error in ["403", "429", "network timeout"] {
                assert_eq!(
                    scan_pages(&tagged("1.0.0"), |page| {
                        if page == 1 {
                            Ok(body.clone())
                        } else {
                            Err(error.into())
                        }
                    }),
                    UpdateCheckOutcome::Failed {
                        stage: "fetch",
                        message: error.into()
                    }
                );
            }
        }
        assert!(matches!(
            scan_pages(&tagged("1.0.0"), |_| Ok("oops".into())),
            UpdateCheckOutcome::Failed { stage: "parse", .. }
        ));
    }

    #[test]
    fn reentering_settings_after_bad_digest_stays_manual() {
        let entry = release_json("v88.0.0", &[ZIP, SUMS]);
        let body = serde_json::json!([entry]).to_string();
        let release = || {
            parse_releases_page(&body, &installed_version())
                .unwrap()
                .0
                .unwrap()
        };
        let failed = release();
        assert!(
            verify_sha256(b"changed", "invalid", ZIP)
                .inspect_err(|_| failed.remember_failure())
                .is_err()
        );
        let reopened = UpdateCheckOutcome::Available(release());
        let auto_probe = InstallProbe {
            mode: UpdateMode::Automatic,
            legacy_uninstaller: false,
        };
        let manual_probe = InstallProbe {
            mode: UpdateMode::Manual {
                reason: "portable".into(),
            },
            legacy_uninstaller: false,
        };
        assert_eq!(
            UpdateUiState::derive(Some(&reopened), Some(&auto_probe), false, false),
            UpdateUiState::ManualAvailable
        );

        let outcome = UpdateCheckOutcome::Available(sample_release());
        let state = |probe, failed| UpdateUiState::derive(Some(&outcome), probe, false, failed);
        assert_eq!(state(None, false), UpdateUiState::Probing);
        assert_eq!(state(Some(&auto_probe), false), UpdateUiState::Installable);
        assert_eq!(
            state(Some(&auto_probe), true),
            UpdateUiState::ManualAvailable
        );
        assert_eq!(state(None, true), UpdateUiState::ManualAvailable);
        assert_eq!(
            state(Some(&manual_probe), false),
            UpdateUiState::ManualAvailable
        );
    }

    fn managed(dir: &Path, version: &str) -> Vec<String> {
        fs::create_dir_all(dir).unwrap();
        fs::write(dir.join("clipmini.exe"), version).unwrap();
        let build = serde_json::json!({"version": version, "files": []});
        fs::write(dir.join("Clipmini-build.json"), build.to_string()).unwrap();
        let entries = installation_inventory(dir).unwrap();
        fs::write(dir.join(INSTALL_MARKER), entries.join("\n")).unwrap();
        entries
    }

    #[test]
    fn programs_junction_is_rejected_even_when_canonical_paths_match() {
        let root = TestDir::new("junction");
        let actual = root.path().join("real");
        managed(&actual.join("Clipmini"), "1.0.0");
        let programs = root.path().join("Programs");
        let result = Command::new("cmd.exe")
            .args(["/D", "/C", "mklink", "/J", "Programs", "real"])
            .current_dir(root.path())
            .creation_flags(CREATE_NO_WINDOW.0)
            .output()
            .unwrap();
        assert!(result.status.success(), "{result:?}");
        let dir = programs.join("Clipmini");
        assert_eq!(
            fs::canonicalize(&dir).unwrap(),
            fs::canonicalize(actual.join("Clipmini")).unwrap()
        );
        assert!(verify_install_dir(&dir, &dir).is_err());
        assert!(verify_install_dir(&actual.join("Clipmini"), &dir).is_err());
        fs::remove_dir(programs).unwrap();
    }

    #[test]
    fn only_helper_copy_and_own_staging_tree_can_enter_cleanup() {
        let root = TestDir::new("helper");
        let temp = root.path();
        let data = temp.join("Clipmini");
        let stage = staging_dir_for(&tagged("3.0.0"), 456, &data);
        let exe = temp.join("clipmini-updater-456-0123456789abcdef.exe");
        fs::write(&exe, "1.0.0").unwrap();
        fs::create_dir_all(stage.join("extracted")).unwrap();
        let helper = HelperArgs {
            mode: HelperMode::Zip,
            parent_pid: 456,
            install_dir: temp.join("Programs/Clipmini"),
            staging_dir: stage.clone(),
            staged_app_dir: stage.join("extracted"),
            helper_exe_path: exe.clone(),
            expected_sha256: None,
        };
        assert!(owns_staging(&helper, &exe, temp, &data));
        // Case-insensitive helper exe path should still match on Windows.
        let mut upper_helper = HelperArgs {
            mode: HelperMode::Zip,
            parent_pid: helper.parent_pid,
            install_dir: helper.install_dir.clone(),
            staged_app_dir: helper.staged_app_dir.clone(),
            staging_dir: helper.staging_dir.clone(),
            helper_exe_path: temp.join("CLIPMINI-UPDATER-456-0123456789ABCDEF.EXE"),
            expected_sha256: None,
        };
        assert!(owns_staging(&upper_helper, &exe, temp, &data));
        upper_helper.staging_dir = data.join("updates").join("3.0.0-456");
        assert!(!owns_staging(&upper_helper, &exe, temp, &data));
        assert!(!owns_staging(
            &helper,
            &temp.join("clipmini.exe"),
            temp,
            &data
        ));
        assert!(!owns_staging(&helper, &exe, temp, temp));
        let original = managed(&helper.install_dir, "1.0.0");
        check_upgrade(&helper.install_dir, &tagged("3.0.0"), &exe, &original).unwrap();
        fs::write(&exe, "other").unwrap();
        assert!(check_upgrade(&helper.install_dir, &tagged("3.0.0"), &exe, &original).is_err());
        let newer = managed(&helper.install_dir, "4.0.0");
        fs::write(&exe, "4.0.0").unwrap();
        assert!(check_upgrade(&helper.install_dir, &tagged("3.0.0"), &exe, &newer).is_err());
        assert!(
            swap_install_dirs(&helper.install_dir, &helper.staged_app_dir, 456, &original).is_err()
        );
        assert!(owns_install(&helper.install_dir, &newer));
        let other = staging_dir_for(&tagged("4.0.0"), 999, &data);
        fs::create_dir(&other).unwrap();
        cleanup_staging(&stage);
        assert!(!stage.exists() && other.exists());
        cleanup_staging(&other);
        assert!(!data.join("updates").exists() && data.exists());
    }

    #[test]
    fn rollback_restores_only_the_matching_pair() {
        for changed in ["none", "backup", "install"] {
            let root = TestDir::new("rollback");
            let dir = root.path().join("Clipmini");
            let stage = root.path().join("staged");
            let original = managed(&dir, "1.0.0");
            let updated = managed(&stage, "2.0.0");
            let backup = swap_install_dirs(&dir, &stage, 123, &original).unwrap();
            if changed == "none" {
                rollback(&dir, &stage, &backup, &original, &updated).unwrap();
                assert!(owns_install(&dir, &original) && !backup.exists());
            } else {
                let path = if changed == "backup" { &backup } else { &dir };
                let newer = managed(path, "3.0.0");
                assert!(rollback(&dir, &stage, &backup, &original, &updated).is_err());
                assert!(owns_install(path, &newer));
                assert!(dir.exists() && backup.exists() && !stage.exists());
            }
        }
    }

    #[test]
    fn probe_runs_off_thread_and_test_binary_is_manual() {
        let caller = thread::current().id();
        let (tx, rx) = std::sync::mpsc::channel();
        spawn_probe(move |probe| tx.send((thread::current().id(), probe)).unwrap()).unwrap();
        let (worker, probe) = rx.recv_timeout(Duration::from_secs(10)).unwrap();
        assert_ne!(caller, worker);
        assert!(matches!(probe.mode, UpdateMode::Manual { reason } if !reason.is_empty()));
    }

    #[test]
    fn protection_requires_dword_one_and_matching_install_location() {
        assert!(UNINSTALL_KEY.ends_with("3F2A}}_is1"));
        let root = TestDir::new("registration");
        let dir = root.path().join("Clipmini");
        fs::create_dir(&dir).unwrap();
        assert!(!legacy_uninstaller(&dir, None)); // portable
        fs::write(dir.join("unins000.exe"), "inno").unwrap();
        assert!(legacy_uninstaller(&dir, None));
        for value in [None, Some(0), Some(2), Some(1)] {
            assert_eq!(
                legacy_uninstaller(&dir, Some((dir.clone(), value))),
                value != Some(1)
            );
        }
        assert!(legacy_uninstaller(
            &dir,
            Some((root.path().to_owned(), Some(1)))
        ));
        fs::write(dir.join("uninstall.ps1"), "legacy").unwrap();
        assert!(legacy_uninstaller(&dir, Some((dir.clone(), Some(1)))));
        fs::remove_file(dir.join("unins000.exe")).unwrap();
        fs::write(
            dir.join("uninstall.ps1"),
            include_bytes!("../../uninstall.ps1"),
        )
        .unwrap();
        assert!(!legacy_uninstaller(&dir, None));
    }

    #[test]
    fn versions_follow_semver_precedence() {
        assert!(tagged("v0.10.0") > tagged("0.9.9"));
        assert!(tagged("0.5.0") > tagged("0.5.0-rc.11"));
        assert!(tagged("0.5.0-rc.11") > tagged("0.5.0-rc.2"));
        assert!(tagged("0.5.0-beta") > tagged("0.5.0-123"));
        assert!(tagged("0.5.0-beta.1") > tagged("0.5.0-beta"));
        assert_eq!(tagged("0.5.0+8"), tagged("v0.5.0+12"));
        assert_eq!(tagged("0.5.0").to_string(), "0.5.0");
    }

    #[test]
    fn version_parser_rejects_malformed_tags() {
        for tag in [
            "0.5",
            "0.05.0",
            "0.5.0-rc.01",
            "0.5.0+",
            "0.5.0+8+9",
            "1.2.3.4",
        ] {
            assert!(Version::parse(tag).is_none(), "{tag}");
        }
    }

    #[test]
    fn only_the_newest_stable_release_is_selected() {
        let fixture = r#"[
            {"tag_name":"v9.0.0","draft":true,"prerelease":false},
            {"tag_name":"v0.9.9","draft":false,"prerelease":false},
            {"tag_name":"v0.10.0","draft":false,"prerelease":false,"assets":[
                {"name":"Clipmini-0.10.0-arm64.zip","browser_download_url":"https://github.com/UnsplashZ/Clipmini/releases/download/v0.10.0/Clipmini-0.10.0-arm64.zip"},
                {"name":"Clipmini-0.10.0-macos-x86_64.zip","browser_download_url":"https://github.com/UnsplashZ/Clipmini/releases/download/v0.10.0/Clipmini-0.10.0-macos-x86_64.zip"},
                {"name":"Clipmini-0.10.0-windows-x64.zip","size":12345,"browser_download_url":"https://github.com/UnsplashZ/Clipmini/releases/download/v0.10.0/Clipmini-0.10.0-windows-x64.zip"},
                {"name":"SHA256SUMS.txt","browser_download_url":"https://github.com/UnsplashZ/Clipmini/releases/download/v0.10.0/SHA256SUMS.txt"}
            ]},
            {"tag_name":"v0.11.0-rc.1","draft":false,"prerelease":false},
            {"tag_name":"nightly","draft":false,"prerelease":false}
        ]"#;
        let installed = tagged("0.5.3");
        let (release, count) = parse_releases_page(fixture, &installed).unwrap();
        let release = release.unwrap();
        assert_eq!(count, 5);
        assert_eq!(release.tag, "v0.10.0");
        assert_eq!(
            release.download_name.as_deref(),
            Some("Clipmini-0.10.0-windows-x64.zip")
        );
        assert!(release.checksums_url.is_some());
        assert!(
            parse_releases_page(fixture, &tagged("0.10.0"))
                .unwrap()
                .0
                .is_none()
        );
    }

    #[test]
    fn only_https_github_hosts_are_trusted() {
        for host in [
            "github.com",
            "api.github.com",
            "objects.githubusercontent.com",
            "release-assets.githubusercontent.com",
            "github-releases.githubusercontent.com",
        ] {
            assert!(trusted_url(&format!("https://{host}/asset?sig=123")));
            assert!(!trusted_url(&format!("http://{host}/asset")));
        }
        for url in [
            "https://evil.example/asset",
            "https://evil.example@github.com/asset",
            "https://github.com@evil.example/",
            "https://github.com:8888/file",
            "file:///tmp/archive",
            "https://raw.githubusercontent.com/file",
            "https://github.com\\@evil.example/",
        ] {
            assert!(!trusted_url(url), "{url}");
        }
    }

    #[test]
    fn checksum_manifest_verification() {
        let digest = sha256_hex(b"abc");
        assert_eq!(
            digest,
            "ba7816bf8f01cfea414140de5dae2223b00361a396177a9cb410ff61f20015ad"
        );
        let manifest = format!("# release\n{digest}  Clipmini-0.6.0-x64.zip\n");
        assert!(verify_sha256(b"abc", &manifest, "Clipmini-0.6.0-x64.zip").is_ok());
        assert!(verify_sha256(b"abd", &manifest, "Clipmini-0.6.0-x64.zip").is_err());
        assert!(verify_sha256(b"abc", &manifest, "other.zip").is_err());
        let dup = format!("{digest}  Clipmini-0.6.0-x64.zip\n{digest}  Clipmini-0.6.0-x64.zip\n");
        assert!(verify_sha256(b"abc", &dup, "Clipmini-0.6.0-x64.zip").is_err());
        for invalid in [
            format!("{digest}  test.zip "),
            format!("{digest} test.zip"),
            format!("{digest}  test.zip\nbad  test.zip"),
            format!("{digest}  test.zip\n{digest} *test.zip"),
        ] {
            assert!(verify_sha256(b"abc", &invalid, "test.zip").is_err());
        }
    }

    fn zip_fixture(names: &[&str]) -> Vec<u8> {
        use std::io::{Cursor, Write};
        let mut writer = zip::ZipWriter::new(Cursor::new(Vec::new()));
        let options = zip::write::SimpleFileOptions::default();
        for &name in names {
            if name == "link" {
                writer.add_symlink(name, "clipmini.exe", options).unwrap();
            } else if name.ends_with('/') {
                writer.add_directory(name, options).unwrap();
            } else {
                writer.start_file(name, options).unwrap();
                writer.write_all(b"payload").unwrap();
            }
        }
        writer.finish().unwrap().into_inner()
    }

    #[test]
    fn structured_zip_handles_unicode_and_rejects_unsafe_entries_before_writing() {
        let root = TestDir::new("zip");
        let good = zip_fixture(&[
            "clipmini.exe",
            "zh-CN/",
            "zh-CN/中文 资源.pri",
            "en-US/resources.pri",
        ]);
        extract_zip(&good, root.path()).unwrap();
        assert_eq!(
            fs::read(root.path().join("zh-CN/中文 资源.pri")).unwrap(),
            b"payload"
        );
        for name in [
            "../outside",
            "a/../file",
            "/root",
            "C:/app",
            "a\\b",
            "a:stream",
            "dir//file",
            "AUX.txt",
            "dir/file.",
            "link",
            "CLIPMINI.EXE",
            "unins000.exe",
            INSTALL_MARKER,
        ] {
            let stage = TestDir::new("rejected");
            let bytes = zip_fixture(&["clipmini.exe", name]);
            assert!(extract_zip(&bytes, stage.path()).is_err(), "{name}");
            assert_eq!(fs::read_dir(stage.path()).unwrap().count(), 0, "{name}");
        }
        assert!(extract_zip(&zip_fixture(&[]), root.path()).is_err());
        assert!(extract_zip(&good[..good.len() / 2], root.path()).is_err());
    }

    fn sample_release() -> ReleaseInfo {
        ReleaseInfo {
            tag: "v0.6.0".into(),
            version: tagged("0.6.0"),
            download_url: Some(
                "https://github.com/UnsplashZ/Clipmini/releases/download/v0.6.0/Clipmini-0.6.0-windows-x64.zip"
                    .into(),
            ),
            download_name: Some("Clipmini-0.6.0-windows-x64.zip".into()),
            setup_url: None,
            setup_name: None,
            checksums_url: Some(
                "https://github.com/UnsplashZ/Clipmini/releases/download/v0.6.0/SHA256SUMS.txt"
                    .into(),
            ),
            invalid_checksums: false,
        }
    }

    struct TestDir {
        path: PathBuf,
    }

    impl TestDir {
        fn new(label: &str) -> Self {
            let path = std::env::temp_dir().join(format!(
                "clipmini-update-test-{}-{label}-{:016x}",
                std::process::id(),
                helper_nonce()
            ));
            std::fs::create_dir_all(&path).expect("create test directory");
            Self { path }
        }

        fn path(&self) -> &Path {
            &self.path
        }
    }

    impl Drop for TestDir {
        fn drop(&mut self) {
            let _ = std::fs::remove_dir_all(&self.path);
        }
    }

    #[test]
    fn cleanup_handles_spaces_and_shell_metacharacters() {
        let dir = TestDir::new("a & b !test! %TEMP% (helper)");
        let path = dir.path().join("clipmini-updater-test.exe");
        let other = dir.path().join("other.exe");
        fs::write(&path, b"helper").unwrap();
        fs::write(&other, b"keep").unwrap();
        assert!(cleanup_command(&path).status().unwrap().success());
        assert!(!path.exists());
        assert_eq!(fs::read(other).unwrap(), b"keep");
    }

    #[test]
    fn update_refuses_unmanaged_mixed_and_cargo_directories() {
        let root = TestDir::new("inventory");
        let dir = root.path().join("Clipmini");
        fs::create_dir(&dir).unwrap();
        fs::write(dir.join("clipmini.exe"), b"app").unwrap();
        assert!(verify_install_dir(&dir, &dir).is_err());
        let manifest = installation_inventory(&dir).unwrap().join("\n");
        fs::write(dir.join(INSTALL_MARKER), &manifest).unwrap();
        verify_install_dir(&dir, &dir).unwrap();
        assert!(verify_install_dir(&dir, root.path()).is_err());
        fs::create_dir(dir.join("photos")).unwrap();
        assert!(verify_install_dir(&dir, &dir).is_err());
        fs::remove_dir(dir.join("photos")).unwrap();
        fs::write(dir.join("notes.txt"), b"personal").unwrap();
        assert!(verify_install_dir(&dir, &dir).is_err());
        fs::remove_file(dir.join(INSTALL_MARKER)).unwrap();
        let legacy = installation_inventory(&dir).unwrap().join("\n");
        fs::write(dir.join(".clipmini-install-v1"), legacy).unwrap();
        assert!(verify_install_dir(&dir, &dir).is_err());
        assert_eq!(fs::read(dir.join("notes.txt")).unwrap(), b"personal");
        let cargo = root.path().join("target/release");
        fs::create_dir_all(&cargo).unwrap();
        fs::write(cargo.join("clipmini.exe"), b"app").unwrap();
        fs::write(cargo.join(INSTALL_MARKER), manifest).unwrap();
        assert!(verify_install_dir(&cargo, &cargo).is_err());
    }

    #[test]
    fn staged_files_must_match_release_version_and_packaged_inventory() {
        let root = TestDir::new("payload");
        let dir = root.path();
        fs::write(dir.join("clipmini.exe"), b"app").unwrap();
        let package = serde_json::json!({
            "version": "0.7.0",
            "files": installation_inventory(dir).unwrap(),
        });
        fs::write(dir.join("Clipmini-build.json"), package.to_string()).unwrap();
        let version = tagged("0.7.0");
        assert_eq!(
            verify_payload(dir, &version).unwrap(),
            installation_inventory(dir).unwrap()
        );
        assert!(verify_payload(dir, &tagged("0.8.0")).is_err());
        fs::write(dir.join("extra.txt"), b"unknown").unwrap();
        assert!(verify_payload(dir, &version).is_err());
        fs::remove_file(dir.join("extra.txt")).unwrap();
        fs::write(dir.join("clipmini.exe"), b"changed").unwrap();
        assert!(verify_payload(dir, &version).is_err());
    }

    #[test]
    #[ignore = "requires CLIPMINI_TEST_ZIP from build-installer.ps1"]
    fn packaged_windows_zip_matches_the_application_inventory() {
        let path = std::env::var_os("CLIPMINI_TEST_ZIP").expect("Set CLIPMINI_TEST_ZIP");
        let bytes = fs::read(path).unwrap();
        assert!(bytes.len() <= MAX_ASSET_BYTES);
        let root = TestDir::new("release-zip");
        extract_zip(&bytes, root.path()).unwrap();
        let app = find_app_dir(root.path()).unwrap();
        verify_payload(&app, &installed_version()).unwrap();
        assert!(app.join("Clipmini.ico").is_file());
        assert!(app.join("Microsoft.UI.Xaml.dll").is_file());
    }

    #[test]
    fn cancelled_download_cannot_enter_helper_phase() {
        let state = AtomicU8::new(CANCELLED);
        assert!(begin_install(&state).is_err());
        assert_eq!(state.load(Ordering::SeqCst), CANCELLED);
        state.store(DOWNLOADING, Ordering::SeqCst);
        begin_install(&state).unwrap();
        assert_eq!(state.load(Ordering::SeqCst), INSTALLING);
    }

    #[test]
    fn failed_swap_restores_original_install() {
        let root = TestDir::new("restore");
        let dir = root.path().join("Clipmini");
        fs::create_dir(&dir).unwrap();
        fs::write(dir.join("clipmini.exe"), b"app").unwrap();
        let manifest = installation_inventory(&dir).unwrap().join("\n");
        fs::write(dir.join(INSTALL_MARKER), manifest).unwrap();
        let original = verified_inventory(&dir).unwrap();
        assert!(swap_install_dirs(&dir, &root.path().join("missing"), 1234, &original).is_err());
        assert!(owns_install(&dir, &original));
        assert!(!backup_path(&dir, 1234).exists());
    }

    #[test]
    fn install_plan_requires_zip_and_trusted_urls() {
        let release = sample_release();
        let plan = plan_install(&release, false).expect("valid plan");
        assert_eq!(plan.kind, InstallKind::Zip);
        assert_eq!(plan.download_name, "Clipmini-0.6.0-windows-x64.zip");
        assert!(plan.download_url.ends_with(".zip"));
        assert!(plan.checksums_url.ends_with("SHA256SUMS.txt"));

        let mut invalid = sample_release();
        invalid.invalid_checksums = true;
        assert!(plan_install(&invalid, false).is_err());

        let mut mixed = sample_release();
        mixed.checksums_url = Some(format!("{RELEASE_DOWNLOAD_PREFIX}v0.7.0/SHA256SUMS.txt"));
        assert!(plan_install(&mixed, false).is_err());
        let mut old = sample_release();
        old.version = installed_version();
        assert!(plan_install(&old, false).is_err());

        let mut missing_url = sample_release();
        missing_url.download_url = None;
        assert!(plan_install(&missing_url, false).is_err());

        let mut missing_name = sample_release();
        missing_name.download_name = None;
        assert!(plan_install(&missing_name, false).is_err());

        let mut missing_checksums = sample_release();
        missing_checksums.checksums_url = None;
        assert!(plan_install(&missing_checksums, false).is_err());

        let mut non_zip = sample_release();
        non_zip.download_name = Some("Clipmini-0.6.0-windows-x64.tar.gz".into());
        assert!(plan_install(&non_zip, false).is_err());

        let mut traversal = sample_release();
        traversal.download_name = Some("../Clipmini.zip".into());
        assert!(plan_install(&traversal, false).is_err());

        let mut bad_url = sample_release();
        bad_url.download_url = Some("https://evil.example/Clipmini.zip".into());
        assert!(plan_install(&bad_url, false).is_err());

        let mut bad_checksums = sample_release();
        bad_checksums.checksums_url =
            Some("http://github.com/UnsplashZ/Clipmini/SHA256SUMS.txt".into());
        assert!(plan_install(&bad_checksums, false).is_err());

        let mut upper_name = sample_release();
        upper_name.download_name = Some("Clipmini-0.6.0-windows-x64.ZIP".into());
        assert!(plan_install(&upper_name, false).is_err());
        upper_name.download_url = Some(format!(
            "{RELEASE_DOWNLOAD_PREFIX}v0.6.0/Clipmini-0.6.0-windows-x64.ZIP"
        ));
        assert!(plan_install(&upper_name, false).is_ok());

        assert!(is_update_asset_name("Clipmini-0.6.0-windows-x64.zip"));
        assert!(!is_update_asset_name(".zip"));
        assert!(!is_update_asset_name("archive.zip.exe"));
        assert!(!is_update_asset_name("dir\\file.zip"));
    }

    #[test]
    fn release_parses_setup_asset_and_legacy_uninstaller_selects_installer() {
        let setup_name = "Clipmini-0.6.0-windows-x64-setup.exe";
        let body = serde_json::json!([release_json("v0.6.0", &[ZIP, setup_name, SUMS])]).to_string();
        let (release, _) = parse_releases_page(&body, &tagged("0.5.0")).unwrap();
        let release = release.unwrap();
        assert_eq!(release.setup_name.as_deref(), Some(setup_name));
        assert_eq!(
            release.setup_url.as_deref(),
            Some(format!("{RELEASE_DOWNLOAD_PREFIX}v0.6.0/{setup_name}").as_str())
        );

        let normal_plan = plan_install(&release, false).unwrap();
        assert_eq!(normal_plan.kind, InstallKind::Zip);
        assert_eq!(normal_plan.download_name, ZIP);

        let legacy_plan = plan_install(&release, true).unwrap();
        assert_eq!(legacy_plan.kind, InstallKind::Installer);
        assert_eq!(legacy_plan.download_name, setup_name);

        // Setup-only release is manual when uninstaller is already protected,
        // and automatic via installer when legacy_uninstaller is true.
        let setup_only_body =
            serde_json::json!([release_json("v0.6.0", &[setup_name, SUMS])]).to_string();
        let setup_only = parse_releases_page(&setup_only_body, &tagged("0.5.0"))
            .unwrap()
            .0
            .unwrap();
        assert!(plan_install(&setup_only, false).is_err());
        let plan = plan_install(&setup_only, true).unwrap();
        assert_eq!(plan.kind, InstallKind::Installer);
        assert_eq!(plan.download_name, setup_name);

        let outcome = UpdateCheckOutcome::Available(setup_only);
        assert_eq!(
            UpdateUiState::derive(Some(&outcome), None, false, false),
            UpdateUiState::Probing
        );
        assert_eq!(
            UpdateUiState::derive(
                Some(&outcome),
                Some(&InstallProbe {
                    mode: UpdateMode::Automatic,
                    legacy_uninstaller: false,
                }),
                false,
                false
            ),
            UpdateUiState::ManualAvailable
        );
        assert_eq!(
            UpdateUiState::derive(
                Some(&outcome),
                Some(&InstallProbe {
                    mode: UpdateMode::Automatic,
                    legacy_uninstaller: true,
                }),
                false,
                false
            ),
            UpdateUiState::Installable
        );
    }

    #[test]
    fn repair_mode_allows_current_version_only_when_legacy_uninstaller() {
        let current = installed_version();
        let tag = format!("v{current}");
        let setup_name = format!("Clipmini-{current}-windows-x64-setup.exe");
        let body = release_json(&tag, &[ZIP, &setup_name, SUMS]).to_string();
        let release = parse_release_for_version(&body, &current).unwrap();
        let plan = plan_repair(&release, true).unwrap();
        assert_eq!(plan.kind, InstallKind::Installer);
        assert_eq!(plan.download_name, setup_name);

        // Protected uninstaller cannot enter repair mode.
        assert!(plan_repair(&release, false).is_err());
        // Normal update still refuses same version even for legacy uninstaller.
        assert!(plan_install(&release, true).is_err());
        // Repair mode rejects releases without setup.exe.
        let zip_only_body = release_json(&tag, &[ZIP, SUMS]).to_string();
        let zip_only = parse_release_for_version(&zip_only_body, &current).unwrap();
        assert!(plan_repair(&zip_only, true).is_err());
        // Repair mode rejects different version.
        let newer = sample_release();
        assert!(plan_repair(&newer, true).is_err());
        // Parsing rejects draft/prerelease/mismatched tags.
        let mut draft = release_json(&tag, &[&setup_name, SUMS]);
        draft["draft"] = true.into();
        assert!(parse_release_for_version(&draft.to_string(), &current).is_err());
        assert!(
            parse_release_for_version(&release_json("v9.9.9", &[&setup_name, SUMS]).to_string(), &current)
                .is_err()
        );
    }

    #[test]
    fn verify_main_process_name_is_case_insensitive() {
        for name in ["clipmini.exe", "Clipmini.exe", "CLIPMINI.EXE"] {
            assert!(is_clipmini_exe_name(OsStr::new(name)), "{name}");
        }
        assert!(!is_clipmini_exe_name(OsStr::new("other.exe")));
        assert!(!is_clipmini_exe_name(OsStr::new("clipmini.exe.bak")));
    }

    #[test]
    fn strip_verbatim_prefix_handles_drive_and_rejects_unc() {
        assert_eq!(
            strip_verbatim_prefix(Path::new(r"\\?\C:\Users\Test\Clipmini")),
            Some(PathBuf::from(r"C:\Users\Test\Clipmini"))
        );
        assert_eq!(
            strip_verbatim_prefix(Path::new(r"C:\Users\Test\Clipmini")),
            Some(PathBuf::from(r"C:\Users\Test\Clipmini"))
        );
        assert_eq!(
            strip_verbatim_prefix(Path::new(r"\\?\UNC\server\share\Clipmini")),
            None
        );
    }

    #[test]
    fn staging_nonce_format_and_pruning_dead_pids() {
        let root = TestDir::new("prune");
        let data = root.path().join("Clipmini");
        let version = tagged("0.6.0");
        let dead = staging_dir_for_nonce(&version, 111, 0x0123456789abcdef, &data);
        let alive = staging_dir_for_nonce(&version, 222, 0xfedcba9876543210, &data);
        let unrelated = data.join("updates").join("keep-me");
        let bad_nonce = data.join("updates").join("0.6.0-111-NOTHEX1234567890");
        for dir in [&dead, &alive, &unrelated, &bad_nonce] {
            fs::create_dir_all(dir).unwrap();
        }
        assert_eq!(
            parse_staging_dir_name("0.6.0-111-0123456789abcdef"),
            Some((version.clone(), 111, 0x0123456789abcdef))
        );
        assert_eq!(
            parse_staging_dir_name("0.6.0-rc.1-111-0123456789abcdef"),
            Some((tagged("0.6.0-rc.1"), 111, 0x0123456789abcdef))
        );
        for invalid in [
            "0.6.0-111",
            "0.6.0-0-0123456789abcdef",
            "0.6.0-111-0123456789abcde",
            "0.6.0-111-0123456789ABCDEF",
            "0.6.0-abc-0123456789abcdef",
        ] {
            assert!(parse_staging_dir_name(invalid).is_none(), "{invalid}");
        }
        prune_stale_staging_dirs(&data, |pid| pid == 222);
        assert!(!dead.exists());
        assert!(alive.exists());
        assert!(unrelated.exists());
        assert!(bad_nonce.exists());
    }

    #[test]
    fn retry_rename_with_guard_retries_transient_failure_and_respects_guard() {
        let root = TestDir::new("retry-rename");
        let from = root.path().join("from");
        let to = root.path().join("to");
        // Missing source exhausts retries and returns an error.
        let mut calls = 0;
        let err = retry_rename_with_guard(&from, &to, 3, Duration::from_millis(1), || {
            calls += 1;
            Ok(())
        });
        assert!(err.is_err());
        assert_eq!(calls, 3);

        // Guard failure aborts immediately without retrying.
        let mut calls = 0;
        let err = retry_rename_with_guard(&from, &to, 3, Duration::from_millis(1), || {
            calls += 1;
            Err("aborted".into())
        });
        assert_eq!(err.as_ref().map_err(String::as_str), Err("aborted"));
        assert_eq!(calls, 1);

        // Existing source succeeds when guard succeeds.
        fs::write(&from, b"ok").unwrap();
        retry_rename_with_guard(&from, &to, 3, Duration::from_millis(1), || Ok(())).unwrap();
        assert!(!from.exists() && to.exists());
    }

    #[test]
    fn checksum_manifest_accepts_uppercase_digest_and_binary_marker() {
        let digest = sha256_hex(b"abc");
        let manifest = format!("{} *Clipmini-0.6.0-x64.zip\n", digest.to_uppercase());
        assert!(verify_sha256(b"abc", &manifest, "Clipmini-0.6.0-x64.zip").is_ok());
    }

    #[test]
    fn https_url_parsing_extracts_host_and_request_target() {
        assert_eq!(
            parse_https_url(
                "https://github.com/UnsplashZ/Clipmini/releases/download/v0.6.0/Clipmini.zip?x=1#frag"
            ),
            Some((
                "github.com",
                "/UnsplashZ/Clipmini/releases/download/v0.6.0/Clipmini.zip?x=1".to_string()
            ))
        );
        assert_eq!(
            parse_https_url("https://github.com:443"),
            Some(("github.com", "/".to_string()))
        );
        assert_eq!(
            parse_https_url("https://github.com?token=1"),
            Some(("github.com", "/?token=1".to_string()))
        );
        assert_eq!(parse_https_url("http://github.com/x"), None);
        assert_eq!(parse_https_url("https://evil.example/x"), None);
    }

    #[test]
    fn redirect_resolution_stays_on_trusted_https_hosts() {
        let start = "https://github.com/UnsplashZ/Clipmini/releases/download/v0.6.0/Clipmini-0.6.0-windows-x64.zip";
        assert_eq!(
            resolve_redirect(
                start,
                "https://release-assets.githubusercontent.com/github-production/123?sig=abc"
            )
            .unwrap(),
            "https://release-assets.githubusercontent.com/github-production/123?sig=abc"
        );
        assert_eq!(
            resolve_redirect(
                start,
                "/UnsplashZ/Clipmini/releases/download/v0.6.0/other.zip"
            )
            .unwrap(),
            "https://github.com/UnsplashZ/Clipmini/releases/download/v0.6.0/other.zip"
        );
        assert_eq!(
            resolve_redirect("https://github.com/a/b/c.zip?x=1#frag", "next.zip").unwrap(),
            "https://github.com/a/b/next.zip"
        );
        assert_eq!(
            resolve_redirect(start, "//objects.githubusercontent.com/x").unwrap(),
            "https://objects.githubusercontent.com/x"
        );
        assert_eq!(
            resolve_redirect("https://github.com/a/b/c.zip?x=1", "?y=2").unwrap(),
            "https://github.com/a/b/c.zip?y=2"
        );
        for bad in [
            "",
            "http://github.com/x",
            "https://evil.example/x",
            "https://github.com@evil.example/x",
            "https://raw.githubusercontent.com/x",
            "/path\\bad",
            "https://github.com/has space",
        ] {
            assert!(resolve_redirect(start, bad).is_err(), "{bad}");
        }
    }

    #[test]
    fn progress_reports_percent_and_megabytes() {
        let mut progress = ProgressReporter::default();
        assert_eq!(
            progress.update(10, Some(1000)).as_deref(),
            Some("Downloading update… 1%")
        );
        assert_eq!(progress.update(15, Some(1000)), None);
        assert_eq!(
            progress.update(30, Some(1000)).as_deref(),
            Some("Downloading update… 3%")
        );
        assert_eq!(
            progress.update(1000, Some(1000)).as_deref(),
            Some("Downloading update… 100%")
        );

        let mut unknown = ProgressReporter::default();
        assert_eq!(unknown.update(100, None), None);
        assert_eq!(
            unknown.update(1024 * 1024, None).as_deref(),
            Some("Downloading update… 1 MB")
        );
        assert_eq!(unknown.update(1024 * 1024 + 10, None), None);
        assert_eq!(
            unknown.update(2 * 1024 * 1024, None).as_deref(),
            Some("Downloading update… 2 MB")
        );
    }

    #[test]
    fn find_app_dir_accepts_root_or_single_wrapper() {
        let empty = TestDir::new("find-empty");
        assert_eq!(find_app_dir(empty.path()), None);

        let root = TestDir::new("find-root");
        std::fs::write(root.path().join("clipmini.exe"), b"exe").unwrap();
        assert_eq!(find_app_dir(root.path()), Some(root.path().to_path_buf()));

        let wrapped = TestDir::new("find-wrapped");
        let nested = wrapped.path().join("Clipmini-0.6.0");
        std::fs::create_dir_all(&nested).unwrap();
        std::fs::write(nested.join("clipmini.exe"), b"exe").unwrap();
        std::fs::write(wrapped.path().join("README.txt"), b"readme").unwrap();
        assert_eq!(find_app_dir(wrapped.path()), Some(nested));
        fs::write(wrapped.path().join("clipmini.exe"), b"app").unwrap();
        assert_eq!(find_app_dir(wrapped.path()), None);

        let ambiguous = TestDir::new("find-ambiguous");
        for name in ["a", "b"] {
            let directory = ambiguous.path().join(name);
            std::fs::create_dir_all(&directory).unwrap();
            std::fs::write(directory.join("clipmini.exe"), b"exe").unwrap();
        }
        assert_eq!(find_app_dir(ambiguous.path()), None);

        let deep = TestDir::new("find-deep");
        let directory = deep.path().join("a").join("b");
        std::fs::create_dir_all(&directory).unwrap();
        std::fs::write(directory.join("clipmini.exe"), b"exe").unwrap();
        assert_eq!(find_app_dir(deep.path()), None);
    }

    #[test]
    fn backup_path_and_swap_refuse_existing_backup() {
        let install = Path::new(r"C:\Users\test\AppData\Local\Programs\Clipmini");
        assert_eq!(
            backup_path(install, 4321),
            PathBuf::from(r"C:\Users\test\AppData\Local\Programs\Clipmini.old-4321")
        );

        let root = TestDir::new("collision");
        let install = root.path().join("Clipmini");
        let backup = backup_path(&install, 4321);
        fs::create_dir(&backup).unwrap();
        fs::write(backup.join("personal.txt"), b"keep").unwrap();
        assert!(swap_install_dirs(&install, root.path(), 4321, &[]).is_err());
        assert_eq!(fs::read(backup.join("personal.txt")).unwrap(), b"keep");
    }

    #[test]
    fn staging_dir_is_version_pid_and_nonce_under_updates() {
        let base = Path::new(r"C:\Users\test\AppData\Local\Clipmini");
        assert_eq!(
            staging_dir_for_nonce(&tagged("0.6.0"), 4321, 0x0123456789abcdef, base),
            base.join("updates").join("0.6.0-4321-0123456789abcdef")
        );
        let generated = staging_dir_for(&tagged("0.6.0"), 4321, base);
        let name = generated.file_name().unwrap().to_str().unwrap();
        assert_eq!(
            parse_staging_dir_name(name).map(|(v, p, _)| (v, p)),
            Some((tagged("0.6.0"), 4321))
        );
    }

    #[test]
    fn helper_arguments_parse_strictly() {
        let valid: Vec<OsString> = [
            "4321",
            r"C:\Users\test\AppData\Local\Programs\Clipmini",
            r"C:\Users\test\AppData\Local\Clipmini\updates\0.6.0-4321-0123456789abcdef\extracted\Clipmini",
            r"C:\Users\test\AppData\Local\Clipmini\updates\0.6.0-4321-0123456789abcdef",
            r"C:\Users\test\AppData\Local\Temp\clipmini-updater-4321-0123456789abcdef.exe",
        ]
        .into_iter()
        .map(OsString::from)
        .collect();
        let helper = parse_helper_args(HelperMode::Zip, valid.into_iter()).expect("valid helper args");
        assert_eq!(helper.mode, HelperMode::Zip);
        assert_eq!(helper.parent_pid, 4321);
        assert!(helper.expected_sha256.is_none());
        assert_eq!(
            helper.install_dir,
            PathBuf::from(r"C:\Users\test\AppData\Local\Programs\Clipmini")
        );
        assert_eq!(
            helper.staged_app_dir,
            PathBuf::from(
                r"C:\Users\test\AppData\Local\Clipmini\updates\0.6.0-4321-0123456789abcdef\extracted\Clipmini"
            )
        );
        assert_eq!(
            helper.staging_dir,
            PathBuf::from(
                r"C:\Users\test\AppData\Local\Clipmini\updates\0.6.0-4321-0123456789abcdef"
            )
        );
        assert_eq!(
            helper.helper_exe_path,
            PathBuf::from(
                r"C:\Users\test\AppData\Local\Temp\clipmini-updater-4321-0123456789abcdef.exe"
            )
        );

        let digest = sha256_hex(b"installer");
        let valid_installer: Vec<OsString> = [
            "4321",
            r"C:\Users\test\AppData\Local\Programs\Clipmini",
            r"C:\Users\test\AppData\Local\Clipmini\updates\0.6.0-4321-0123456789abcdef\setup.exe",
            r"C:\Users\test\AppData\Local\Clipmini\updates\0.6.0-4321-0123456789abcdef",
            r"C:\Users\test\AppData\Local\Temp\clipmini-updater-4321-0123456789abcdef.exe",
            &digest,
        ]
        .into_iter()
        .map(OsString::from)
        .collect();
        let installer = parse_helper_args(HelperMode::Installer, valid_installer.into_iter())
            .expect("valid installer args");
        assert_eq!(installer.mode, HelperMode::Installer);
        assert_eq!(installer.expected_sha256.as_deref(), Some(digest.as_str()));

        for bad in [
            vec!["abc", "a", "b", "c", "d"],
            vec!["0", "a", "b", "c", "d"],
            vec!["4321", "a", "b", "c"],
            vec!["4321", "a", "b", "c", "d", "e"],
            vec!["4321", "a", "b", "c", ""],
        ] {
            let args: Vec<OsString> = bad.into_iter().map(OsString::from).collect();
            assert!(parse_helper_args(HelperMode::Zip, args.into_iter()).is_none());
        }
        // Installer mode rejects missing or invalid SHA-256 digest.
        assert!(
            parse_helper_args(
                HelperMode::Installer,
                ["4321", "a", "b", "c", "d"]
                    .into_iter()
                    .map(OsString::from)
            )
            .is_none()
        );
        assert!(
            parse_helper_args(
                HelperMode::Installer,
                ["4321", "a", "b", "c", "d", "not-a-digest"]
                    .into_iter()
                    .map(OsString::from)
            )
            .is_none()
        );
    }

    #[test]
    fn swap_retry_rollback_preserves_underlying_rename_error() {
        let root = TestDir::new("swap-error");
        let dir = root.path().join("Clipmini");
        let missing = root.path().join("does-not-exist");
        let original = managed(&dir, "1.0.0");

        let error = swap_install_dirs_with_retry(
            &dir,
            &missing,
            7777,
            &original,
            true,
            3,
            Duration::from_millis(1),
        )
        .expect_err("swap with missing staged dir must fail");
        assert!(error.rolled_back);
        assert_ne!(error.message, MANUAL_UPDATE);
        assert!(
            error
                .message
                .starts_with("Cannot move the staged update into place:"),
            "unexpected error: {}",
            error.message
        );
        assert!(owns_install(&dir, &original));
        assert!(!backup_path(&dir, 7777).exists());
    }

    #[test]
    fn write_sorted_manifest_sorts_entries_before_writing() {
        let root = TestDir::new("sorted-manifest");
        let mut entries = vec![
            "ccc z.dll".to_string(),
            "aaa a.exe".to_string(),
            "bbb m.txt".to_string(),
        ];
        write_sorted_manifest(root.path(), &mut entries).unwrap();
        let expected = "aaa a.exe\nbbb m.txt\nccc z.dll";
        assert_eq!(
            fs::read_to_string(root.path().join(INSTALL_MARKER)).unwrap(),
            expected
        );
        assert_eq!(entries, ["aaa a.exe", "bbb m.txt", "ccc z.dll"]);
    }

    #[test]
    fn release_info_rejects_duplicate_windows_assets() {
        let tag = "v0.6.0".to_string();
        let version = tagged("0.6.0");
        let asset = |name: &str| GithubAsset {
            name: name.to_string(),
            browser_download_url: format!("{RELEASE_DOWNLOAD_PREFIX}{tag}/{name}"),
        };
        let setup_a = "Clipmini-0.6.0-windows-x64-setup.exe";
        let setup_b = "Clipmini-0.6.0-alt-windows-x64-setup.exe";
        let zip_a = "Clipmini-0.6.0-windows-x64.zip";
        let zip_b = "Clipmini-0.6.0-alt-windows-x64.zip";

        // Two matching ZIPs (distinct or identical names) without setup => None.
        assert!(
            release_info(tag.clone(), version.clone(), &[asset(zip_a), asset(zip_b), asset(SUMS)])
                .is_none()
        );
        assert!(
            release_info(tag.clone(), version.clone(), &[asset(zip_a), asset(zip_a), asset(SUMS)])
                .is_none()
        );

        // Two matching setups without ZIP => None.
        assert!(
            release_info(
                tag.clone(),
                version.clone(),
                &[asset(setup_a), asset(setup_b), asset(SUMS)]
            )
            .is_none()
        );

        // Duplicate ZIP + single valid setup => ZIP cleared, setup remains usable.
        let dup_zip = release_info(
            tag.clone(),
            version.clone(),
            &[asset(zip_a), asset(zip_b), asset(setup_a), asset(SUMS)],
        )
        .expect("unambiguous setup should remain");
        assert!(dup_zip.download_url.is_none());
        assert!(dup_zip.download_name.is_none());
        assert_eq!(dup_zip.setup_name.as_deref(), Some(setup_a));
        assert!(plan_install(&dup_zip, false).is_err());
        assert!(plan_install(&dup_zip, true).is_ok());

        // Valid ZIP + duplicate setup => setup cleared, ZIP remains usable.
        let dup_setup = release_info(
            tag.clone(),
            version,
            &[asset(zip_a), asset(setup_a), asset(setup_b), asset(SUMS)],
        )
        .expect("unambiguous zip should remain");
        assert!(dup_setup.setup_url.is_none());
        assert!(dup_setup.setup_name.is_none());
        assert_eq!(dup_setup.download_name.as_deref(), Some(zip_a));
        assert_eq!(plan_install(&dup_setup, false).unwrap().kind, InstallKind::Zip);
        assert_eq!(plan_install(&dup_setup, true).unwrap().kind, InstallKind::Zip);
    }

    #[test]
    fn verify_sha256_digest_returns_verified_lowercase_digest() {
        let digest = sha256_hex(b"installer-payload");
        let manifest = format!("{}  Clipmini-0.6.0-windows-x64-setup.exe\n", digest.to_uppercase());
        let verified = verify_sha256_digest(
            &digest.to_uppercase(),
            &manifest,
            "Clipmini-0.6.0-windows-x64-setup.exe",
        )
        .unwrap();
        assert_eq!(verified, digest);
        assert!(
            verify_sha256_digest(
                &sha256_hex(b"tampered"),
                &manifest,
                "Clipmini-0.6.0-windows-x64-setup.exe",
            )
            .is_err()
        );
    }

    #[test]
    fn close_once_handle_closes_at_most_once_across_cancel_and_drop() {
        use std::sync::atomic::AtomicUsize;

        static CLOSES: AtomicUsize = AtomicUsize::new(0);
        fn record_close(_: usize) {
            CLOSES.fetch_add(1, Ordering::SeqCst);
        }

        CLOSES.store(0, Ordering::SeqCst);
        let slot: RequestSlot = Mutex::new(None);
        let handle = Arc::new(CloseOnceHandle::with_closer(0x1234, record_close));
        *slot.lock().unwrap() = Some(Arc::clone(&handle));
        assert!(cancel_active_request_in(&slot));
        assert!(!cancel_active_request_in(&slot));
        drop(handle);
        assert_eq!(CLOSES.load(Ordering::SeqCst), 1);

        // Dropping without cancelling still closes exactly once.
        let handle = CloseOnceHandle::with_closer(0x5678, record_close);
        drop(handle);
        assert_eq!(CLOSES.load(Ordering::SeqCst), 2);

        // Concurrent cancel attempts close exactly once.
        let slot = Arc::new(Mutex::new(Some(Arc::new(CloseOnceHandle::with_closer(
            0x9abc,
            record_close,
        )))));
        let barrier = Arc::new(std::sync::Barrier::new(4));
        let workers: Vec<_> = (0..4)
            .map(|_| {
                let slot = Arc::clone(&slot);
                let barrier = Arc::clone(&barrier);
                thread::spawn(move || {
                    barrier.wait();
                    cancel_active_request_in(&slot)
                })
            })
            .collect();
        let closed_by: usize = workers
            .into_iter()
            .map(|worker| usize::from(worker.join().unwrap()))
            .sum();
        assert_eq!(closed_by, 1);
        assert_eq!(CLOSES.load(Ordering::SeqCst), 3);
    }

    #[test]
    fn process_image_matches_and_wait_returns_fast_on_mismatch() {
        assert!(process_image_matches(
            Path::new(r"\\?\C:\Users\Test\AppData\Local\Programs\Clipmini\CLIPMINI.EXE"),
            Path::new(r"C:\Users\test\AppData\Local\Programs\Clipmini\clipmini.exe"),
        ));
        assert!(!process_image_matches(
            Path::new(r"C:\Windows\System32\notepad.exe"),
            Path::new(r"C:\Users\test\AppData\Local\Programs\Clipmini\clipmini.exe"),
        ));

        let root = TestDir::new("pid-mismatch");
        let start = Instant::now();
        wait_for_process_exit(std::process::id(), root.path()).unwrap();
        assert!(start.elapsed() < Duration::from_secs(5));
        wait_for_process_exit(u32::MAX, root.path()).unwrap();
    }
}
