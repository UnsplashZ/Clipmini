//! Verify the archive before extraction and preserve the installed signing identity.

use std::fs;
use std::io;
use std::os::unix::process::CommandExt;
use std::path::{Path, PathBuf};
use std::process::{Command, Stdio};
use std::sync::atomic::{AtomicBool, Ordering};

use objc2_app_kit::NSApplication;
use objc2_foundation::{MainThreadMarker, NSBundle, NSFileManager, NSString};

use super::updates::{installed_version, DownloadedRelease, TempDir, Version};
use super::Strings;

use crate::macos::system::codesign;
const BUNDLE_ID: &str = "com.clipmini.Clipmini";

#[derive(Clone, Copy, Debug, PartialEq, Eq)]
pub(super) enum InstallMode {
    DirectNoReauth,
    ResignedLocalDevNoReauth,
    AdHocReplace,
}

pub(super) struct Install {
    pub mode: InstallMode,
    target: PathBuf,
    staged: PathBuf,
    staging: TempDir,
    cdhash: String,
    original_hash: String,
}

pub(super) enum PreparedInstall {
    Ready(Install),
    RevealOnly {
        zip_path: PathBuf,
        reason: &'static str,
        directory: TempDir,
    },
}

fn manifest_hash<'a>(text: &'a str, name: &str) -> Option<&'a str> {
    let mut matched = None;
    for line in text
        .lines()
        .filter(|line| !line.trim().is_empty() && !line.starts_with('#'))
    {
        let (hash, suffix) = line.split_at_checked(64)?;
        let file = suffix
            .strip_prefix("  ")
            .or_else(|| suffix.strip_prefix(" *"))?;
        if !hash.bytes().all(|byte| byte.is_ascii_hexdigit()) {
            return None;
        }
        if file == name && matched.replace(hash).is_some() {
            return None;
        }
    }
    matched
}

fn checksum_matches(zip: &Path, name: &str, checksums: &str) -> bool {
    let Some(expected) = manifest_hash(checksums, name) else {
        return false;
    };
    let Ok(file) = fs::File::open(zip) else {
        return false;
    };
    // Reading stdin avoids shasum's filename escaping rules.
    Command::new("/usr/bin/shasum")
        .args(["-a", "256"])
        .stdin(file)
        .output()
        .is_ok_and(|output| {
            output.status.success()
                && output
                    .stdout
                    .split(|b| *b == b' ')
                    .next()
                    .is_some_and(|hash| hash.eq_ignore_ascii_case(expected.as_bytes()))
        })
}

fn output(program: &str, args: &[&str], path: &Path) -> Option<String> {
    let result = Command::new(program).args(args).arg(path).output().ok()?;
    if !result.status.success() {
        return None;
    }
    String::from_utf8(result.stdout).ok()
}

fn plist(app: &Path, key: &str) -> Option<String> {
    output(
        "/usr/bin/plutil",
        &["-extract", key, "raw", "-o", "-"],
        &app.join("Contents/Info.plist"),
    )
    .map(|value| value.trim_end_matches('\n').to_owned())
}

fn safe_archive_listing(list: &str) -> bool {
    let mut lines = list.lines();
    // Line 1: "Archive:  ..."
    if lines.next().is_none() {
        return false;
    }
    // Line 2: "Zip file size: <bytes> bytes, number of entries: <N>"
    let Some(header) = lines.next() else {
        return false;
    };
    let Some(expected_count) = header
        .split_once("number of entries:")
        .and_then(|(_, rest)| rest.trim().parse::<usize>().ok())
    else {
        return false;
    };
    if expected_count == 0 {
        return false;
    }
    let mut total = 0u64;
    let mut found_count = 0usize;
    let mut saw_summary = false;
    for line in lines.by_ref() {
        if line.starts_with(|c: char| c.is_ascii_digit()) {
            saw_summary = true;
            break;
        }
        let mut fields = line.split_whitespace();
        let Some(mode) = fields.next() else {
            return false;
        };
        let Some(size) = fields.nth(2).and_then(|n| n.parse::<u64>().ok()) else {
            return false;
        };
        // The filename follows the five compression and timestamp fields.
        let name = fields.skip(5).collect::<Vec<_>>().join(" ");
        total = total.saturating_add(size);
        if !mode.starts_with(['-', 'd'])
            || total > 512 * 1024 * 1024
            || name.is_empty()
            || name.starts_with('/')
            || name.contains('\\')
            || name.split('/').any(|part| part == "..")
        {
            return false;
        }
        found_count += 1;
    }
    saw_summary && found_count == expected_count && lines.next().is_none()
}

fn safe_archive(zip: &Path) -> bool {
    // Clipmini ships ordinary files and directories only. Reject symlink entries
    // before ditto can follow them, and bound the uncompressed payload as well.
    let Some(list) = output("/usr/bin/zipinfo", &["-l"], zip) else {
        return false;
    };
    safe_archive_listing(&list)
}

fn find_bundle(root: &Path) -> Option<PathBuf> {
    let mut pending = vec![root.to_owned()];
    let mut found = None;
    while let Some(dir) = pending.pop() {
        for entry in fs::read_dir(dir).ok()? {
            let entry = entry.ok()?;
            let kind = entry.file_type().ok()?;
            if kind.is_dir() {
                if entry.file_name() == "Clipmini.app" && found.replace(entry.path()).is_some() {
                    return None;
                }
                pending.push(entry.path());
            } else if !kind.is_file() {
                return None;
            }
        }
    }
    found
}

fn valid_bundle(app: &Path, expected: &Version) -> bool {
    if plist(app, "CFBundleIdentifier").as_deref() != Some(BUNDLE_ID)
        || plist(app, "CFBundleShortVersionString")
            .and_then(|v| Version::parse(&v))
            .as_ref()
            != Some(expected)
    {
        return false;
    }
    if plist(app, "CFBundleExecutable").as_deref() != Some("clipmini") {
        return false;
    }
    output(
        "/usr/bin/lipo",
        &["-archs"],
        &app.join("Contents/MacOS/clipmini"),
    )
    .is_some_and(|archs| archs.split_whitespace().any(|arch| arch == "arm64"))
        && codesign(&["--verify", "--strict", "--deep"], app).is_some()
}

#[derive(Debug, PartialEq, Eq)]
enum Signature<'a> {
    AdHoc,
    Development(&'a str),
    Certificate,
}

fn signature(details: &str) -> Option<Signature<'_>> {
    if details.lines().any(|line| line == "Signature=adhoc") {
        return Some(Signature::AdHoc);
    }
    let authority = details
        .lines()
        .find_map(|line| line.strip_prefix("Authority="))?;
    if authority.starts_with("Apple Development: ") {
        Some(Signature::Development(authority))
    } else {
        Some(Signature::Certificate)
    }
}

fn code_hash(details: &str) -> Option<String> {
    details
        .lines()
        .find_map(|line| line.strip_prefix("CDHash="))
        .filter(|hash| hash.len() == 40 && hash.bytes().all(|byte| byte.is_ascii_hexdigit()))
        .map(str::to_owned)
}

fn designated_requirement(text: &str) -> Option<&str> {
    text.lines()
        .find_map(|line| {
            line.trim_start_matches(['#', ' '])
                .strip_prefix("designated => ")
        })
        .filter(|requirement| !requirement.is_empty())
}

fn matching_identities<'a>(identities: &'a str, authority: &str) -> Vec<&'a str> {
    identities
        .lines()
        .filter_map(|line| {
            let (prefix, quoted) = line.trim().split_once('"')?;
            let sha = prefix.split_whitespace().nth(1)?;
            (quoted.strip_suffix('"') == Some(authority)
                && sha.len() == 40
                && sha.bytes().all(|byte| byte.is_ascii_hexdigit()))
            .then_some(sha)
        })
        .collect()
}

fn resign(
    app: &Path,
    authority: &str,
    cancelled: &AtomicBool,
    matches_requirement: impl Fn() -> bool,
) -> bool {
    let Ok(result) = Command::new("/usr/bin/security")
        .args(["find-identity", "-v", "-p", "codesigning"])
        .output()
    else {
        return false;
    };
    if !result.status.success() {
        return false;
    }
    let identities = String::from_utf8_lossy(&result.stdout);
    matching_identities(&identities, authority)
        .into_iter()
        .any(|sha| {
            !cancelled.load(Ordering::Acquire)
                && codesign(
                    &["--force", "--deep", "--sign", sha, "--timestamp=none"],
                    app,
                )
                .is_some()
                && codesign(&["--verify", "--strict", "--deep"], app).is_some()
                && matches_requirement()
        })
}

fn install_mode(
    current: Signature<'_>,
    incoming: Signature<'_>,
    matches_requirement: impl Fn() -> bool,
    sign: impl FnOnce(&str) -> bool,
    strings: Strings,
) -> Result<InstallMode, &'static str> {
    if current == Signature::AdHoc && incoming == Signature::AdHoc {
        return Ok(InstallMode::AdHocReplace);
    }
    if current != Signature::AdHoc && incoming != Signature::AdHoc && matches_requirement() {
        return Ok(InstallMode::DirectNoReauth);
    }
    if let (Signature::Development(authority), Signature::AdHoc) = (current, incoming) {
        if sign(authority) && matches_requirement() {
            return Ok(InstallMode::ResignedLocalDevNoReauth);
        }
        return Err(strings.t(
            "本机证书不可用或重签失败，请手动安装",
            "Local signing identity unavailable; install manually",
        ));
    }
    Err(strings.t(
        "新版签名不匹配，请手动安装",
        "Update signature doesn't match; install manually",
    ))
}

fn prepare_replacement(
    app: &Path,
    target: &Path,
    cancelled: &AtomicBool,
    strings: Strings,
) -> Result<Install, &'static str> {
    let unwritable = strings.t(
        "当前目录不可写，请在 Finder 中手动安装",
        "Current folder isn't writable; install manually in Finder",
    );
    let parent = target.parent().ok_or(unwritable)?;
    let manager = NSFileManager::defaultManager();
    if target.extension().is_none_or(|ext| ext != "app")
        || target.is_symlink()
        || !target.is_dir()
        || ![parent, target]
            .iter()
            .all(|path| manager.isWritableFileAtPath(&NSString::from_str(&path.to_string_lossy())))
        || plist(target, "CFBundleIdentifier").as_deref() != Some(BUNDLE_ID)
    {
        return Err(unwritable);
    }
    let invalid = strings.t(
        "无法校验当前应用签名，请在 Finder 中手动安装",
        "Unable to verify installed signature; install manually",
    );
    codesign(&["--verify", "--strict"], target).ok_or(invalid)?;
    let current = codesign(&["-dv", "--verbose=4"], target).ok_or(invalid)?;
    let original_hash = code_hash(&current).ok_or(invalid)?;
    let current = signature(&current).ok_or(invalid)?;
    let requirements = codesign(&["-d", "-r-"], target).ok_or(invalid)?;
    let requirement = designated_requirement(&requirements);
    if current != Signature::AdHoc && requirement.is_none() {
        return Err(invalid);
    }

    // Both moves in the helper must be renames on the destination volume.
    let staging = TempDir::new(parent).map_err(|_| unwritable)?;
    let staged = staging.path().join("Clipmini.app");
    output(
        "/usr/bin/ditto",
        &[app.to_str().ok_or(unwritable)?],
        &staged,
    )
    .ok_or(unwritable)?;
    let invalid_update = strings.t(
        "无法校验新版签名，请在 Finder 中手动安装",
        "Unable to verify the update signature. Install manually in Finder.",
    );
    let incoming = codesign(&["-dv", "--verbose=4"], &staged).ok_or(invalid_update)?;
    let matches_requirement = || {
        requirement.is_some_and(|dr| {
            codesign(&["--verify", "--strict", "-R", &format!("={dr}")], &staged).is_some()
        })
    };
    let mode = install_mode(
        current,
        signature(&incoming).ok_or(invalid_update)?,
        &matches_requirement,
        |authority| {
            !cancelled.load(Ordering::Acquire)
                && resign(&staged, authority, cancelled, &matches_requirement)
        },
        strings,
    )?;
    codesign(&["--verify", "--strict", "--deep"], &staged).ok_or(invalid_update)?;
    let details = codesign(&["-dv", "--verbose=4"], &staged).ok_or(invalid_update)?;
    let cdhash = code_hash(&details).ok_or(invalid_update)?;
    Ok(Install {
        mode,
        target: target.to_owned(),
        staged,
        staging,
        cdhash,
        original_hash,
    })
}

pub(super) fn prepare(
    download: DownloadedRelease,
    cancelled: &AtomicBool,
    strings: Strings,
) -> Result<PreparedInstall, &'static str> {
    let stop = || {
        if cancelled.load(Ordering::Acquire) {
            Err(strings.t("已取消", "Canceled"))
        } else {
            Ok(())
        }
    };
    stop()?;
    if !download
        .checksums
        .as_deref()
        .is_some_and(|text| checksum_matches(&download.zip_path, &download.zip_name, text))
    {
        return Err(strings.t(
            "下载文件校验失败，请重试",
            "Checksum verification failed. Try again.",
        ));
    }
    stop()?;
    let invalid = strings.t("更新包无效，请重试", "Invalid update package. Try again.");
    let extracted = TempDir::new(download.temp_dir.path()).map_err(|_| invalid)?;
    if !safe_archive(&download.zip_path) {
        return Err(invalid);
    }
    output(
        "/usr/bin/ditto",
        &["-xk", download.zip_path.to_str().ok_or(invalid)?],
        extracted.path(),
    )
    .ok_or(invalid)?;
    stop()?;
    let app = find_bundle(extracted.path()).ok_or(invalid)?;
    if download.version <= installed_version().ok_or(invalid)?
        || !valid_bundle(&app, &download.version)
    {
        return Err(invalid);
    }
    stop()?;
    let target = PathBuf::from(NSBundle::mainBundle().bundlePath().to_string());
    let result = prepare_replacement(&app, &target, cancelled, strings);
    stop()?;
    Ok(match result {
        Ok(install) => PreparedInstall::Ready(install),
        Err(reason) => PreparedInstall::RevealOnly {
            zip_path: download.zip_path,
            reason,
            directory: download.temp_dir,
        },
    })
}

const REPLACE: &str = r#"
set -eu
remaining=15
while kill -0 "$1" 2>/dev/null; do
    if [ "$remaining" -eq 0 ]; then
        /bin/rm -rf "$5"
        exit 1
    fi
    /bin/sleep 1
    remaining=$((remaining - 1))
done
rollback() {
    trap - EXIT HUP INT TERM
    if [ -d "$3" ]; then
        if [ -e "$2" ] || [ -L "$2" ]; then /bin/mv "$2" "$4" || exit 1; fi
        /bin/mv "$3" "$2" || exit 1
    fi
    /bin/rm -rf "$5"
    /usr/bin/open "$2"
    exit 1
}
if [ -e "$3" ] || [ -L "$3" ]; then exit 1; fi
if [ -L "$2" ] || [ -L "$4" ] || ! /usr/bin/codesign --verify --strict -R "=cdhash H\"$CLIPMINI_ORIGINAL_HASH\"" "$2"; then
    /bin/rm -rf "$5"
    exit 1
fi
trap 'rollback "$@"' EXIT HUP INT TERM
/bin/mv "$2" "$3"
/bin/mv "$4" "$2"
/usr/bin/codesign --verify --strict --deep -R "=cdhash H\"$CLIPMINI_UPDATE_HASH\"" "$2"
/usr/bin/open "$2"
trap - EXIT HUP INT TERM
/bin/rm -rf "$5"
"#;

pub(super) fn launch_installer_and_quit(
    install: Install,
    mtm: MainThreadMarker,
) -> Result<(), Box<(Install, io::Error)>> {
    let root = install.staging.path();
    let result = Command::new("/bin/sh")
        .args(["-c", REPLACE, "clipmini-update"])
        .arg(std::process::id().to_string())
        .arg(&install.target)
        .arg(root.join("previous.app"))
        .arg(&install.staged)
        .arg(root)
        .env("CLIPMINI_UPDATE_HASH", &install.cdhash)
        .env("CLIPMINI_ORIGINAL_HASH", &install.original_hash)
        .current_dir("/")
        .process_group(0)
        .stdin(Stdio::null())
        .stdout(Stdio::null())
        .stderr(Stdio::null())
        .spawn();
    if let Err(error) = result {
        return Err(Box::new((install, error)));
    }
    install.staging.keep();
    NSApplication::sharedApplication(mtm).terminate(None);
    Ok(())
}

#[cfg(test)]
mod tests {
    use super::*;
    use Signature::{AdHoc, Certificate, Development};

    const HASH: &str = "ba7816bf8f01cfea414140de5dae2223b00361a396177a9cb410ff61f20015ad";
    const DEV: &str = "Apple Development: Example Name (ABCDEF1234)";

    #[test]
    fn manifest_requires_one_exact_filename_and_digest() {
        let name = "Clipmini 1.zip";
        let manifest = format!("{HASH}  other.zip\r\n{HASH} *{name}\r\n");
        assert_eq!(manifest_hash(&manifest, name), Some(HASH));
        assert_eq!(manifest_hash(&format!("{HASH}  {name}"), name), Some(HASH));
        for bad in [
            format!("{HASH} {name}"),
            format!("{HASH}  dir/{name}"),
            format!("{HASH}  {name}.bak"),
            format!("z{}  {name}", &HASH[1..]),
            format!("{}  {name}", &HASH[1..]),
            format!("{manifest}bad  {name}"),
            manifest.repeat(2),
        ] {
            assert_eq!(manifest_hash(&bad, name), None);
        }
        let dir = TempDir::new(&std::env::temp_dir()).unwrap();
        let zip = dir.path().join(name);
        fs::write(&zip, b"abc").unwrap();
        assert!(checksum_matches(
            &zip,
            name,
            &format!("{} *{name}", HASH.to_uppercase())
        ));
        fs::write(&zip, b"changed").unwrap();
        assert!(!checksum_matches(&zip, name, &manifest));
    }

    #[test]
    fn preparation_requires_checksums_before_extraction_and_honors_cancellation() {
        for (checksums, cancelled, expected) in [
            (None, false, "Checksum verification failed. Try again."),
            (
                Some(format!("{HASH}  other.zip")),
                false,
                "Checksum verification failed. Try again.",
            ),
            (
                Some(format!("{HASH}  app.zip\n{HASH} *app.zip")),
                false,
                "Checksum verification failed. Try again.",
            ),
            (
                Some(format!("{}  app.zip", "0".repeat(64))),
                false,
                "Checksum verification failed. Try again.",
            ),
            (Some(format!("{HASH}  app.zip")), true, "Canceled"),
        ] {
            let temp_dir = TempDir::new(&std::env::temp_dir()).unwrap();
            let zip_path = temp_dir.path().join("app.zip");
            fs::write(&zip_path, b"abc").unwrap();
            let download = DownloadedRelease {
                temp_dir,
                zip_path: zip_path.clone(),
                zip_name: "app.zip".into(),
                version: Version::parse("999.0.0").unwrap(),
                checksums,
            };
            let result = prepare(download, &AtomicBool::new(cancelled), Strings::new(false));
            assert_eq!(result.err(), Some(expected));
            assert!(!zip_path.exists());
        }
    }

    #[test]
    fn helper_cleans_staging_when_the_target_becomes_a_symlink() {
        let dir = TempDir::new(&std::env::temp_dir()).unwrap();
        let target = dir.path().join("Clipmini.app");
        let original = dir.path().join("original.app");
        fs::create_dir(&original).unwrap();
        std::os::unix::fs::symlink(&original, &target).unwrap();
        let staging = TempDir::new(dir.path()).unwrap();
        let root = staging.path().to_owned();
        let result = Command::new("/bin/sh")
            .args(["-c", REPLACE, "test", "2147483647"])
            .arg(&target)
            .arg(root.join("previous.app"))
            .arg(root.join("Clipmini.app"))
            .arg(&root)
            .output()
            .unwrap();
        staging.keep();
        assert!(!result.status.success());
        assert_eq!(fs::read_link(&target).unwrap(), original);
        assert!(original.exists());
        assert!(!root.exists());
    }

    #[test]
    fn safe_archive_listing_checks_entry_count_and_trailing_lines() {
        let valid = "\
Archive:  Clipmini-arm64.zip
Zip file size: 100 bytes, number of entries: 2
drwxr-xr-x  2.0 unx        0 bx        0 stor 26-Dec-29 14:30 Clipmini.app/
-rw-r--r--  2.0 unx       12 b-       10 defN 26-Dec-29 14:30 Clipmini.app/Contents/Info.plist
2 files, 12 bytes uncompressed, 10 bytes compressed:  16.7%
";
        assert!(safe_archive_listing(valid));
        let wrong_count = valid.replace("number of entries: 2", "number of entries: 3");
        assert!(!safe_archive_listing(&wrong_count));
        let missing_summary = valid.lines().take(4).collect::<Vec<_>>().join("\n");
        assert!(!safe_archive_listing(&missing_summary));
        let trailing =
            format!("{valid}lrwxr-xr-x  2.0 unx        5 b-        5 stor 26-Dec-29 14:30 evil\n");
        assert!(!safe_archive_listing(&trailing));
        let zero = "\
Archive:  empty.zip
Zip file size: 22 bytes, number of entries: 0
0 files, 0 bytes uncompressed, 0 bytes compressed:  0.0%
";
        assert!(!safe_archive_listing(zero));
    }

    #[test]
    fn identity_matches_all_valid_exact_authorities() {
        let first = "1234567890ABCDEF1234567890ABCDEF12345678";
        let second = "A".repeat(40);
        let list = format!(
            " 1) {second} \"{DEV} other\"\n 2) not-a-hash \"{DEV}\"\n 3) {first} \"{DEV}\"\n 4) {second} \"{DEV}\"\n"
        );
        assert_eq!(
            matching_identities(&list, DEV),
            vec![first, second.as_str()]
        );
        assert!(matching_identities(&list, "Apple Development: Example Name").is_empty());
        assert_eq!(
            signature(&format!("Authority={DEV}\nAuthority=Apple Root CA")),
            Some(Development(DEV))
        );
        assert_eq!(signature("Signature=adhoc\n"), Some(AdHoc));
        assert_eq!(signature("unsigned"), None);
        assert_eq!(
            designated_requirement("# designated => identifier \"app\" and anchor apple generic\n"),
            Some("identifier \"app\" and anchor apple generic")
        );
    }

    #[test]
    fn only_verified_development_transition_may_resign() {
        let strings = Strings::new(false);
        let never_sign = |_: &str| panic!("unexpected re-sign");
        for current in [Certificate, Development(DEV)] {
            assert_eq!(
                install_mode(current, Certificate, || true, never_sign, strings),
                Ok(InstallMode::DirectNoReauth)
            );
        }
        assert_eq!(
            install_mode(AdHoc, AdHoc, || false, never_sign, strings),
            Ok(InstallMode::AdHocReplace)
        );
        for (old, new) in [
            (Certificate, Certificate),
            (AdHoc, Certificate),
            (Certificate, AdHoc),
        ] {
            assert!(install_mode(old, new, || false, never_sign, strings).is_err());
        }
        for (signed, matches) in [(false, true), (true, false), (true, true)] {
            let result = install_mode(
                Development(DEV),
                AdHoc,
                || matches,
                |identity| signed && identity == DEV,
                strings,
            );
            assert_eq!(
                result.ok(),
                (signed && matches).then_some(InstallMode::ResignedLocalDevNoReauth)
            );
        }
    }

    #[cfg(target_arch = "aarch64")]
    fn signed_fixture(app: &Path) {
        fs::create_dir_all(app.join("Contents/MacOS")).unwrap();
        let info = app.join("Contents/Info.plist");
        fs::copy("packaging/Info.plist", &info).unwrap();
        output(
            "/usr/libexec/PlistBuddy",
            &["-c", "Set :CFBundleShortVersionString 999.0.0"],
            &info,
        )
        .unwrap();
        fs::copy(
            std::env::current_exe().unwrap(),
            app.join("Contents/MacOS/clipmini"),
        )
        .unwrap();
        codesign(&["--force", "--sign", "-", "--timestamp=none"], app).unwrap();
    }

    #[cfg(target_arch = "aarch64")]
    #[test]
    fn ditto_archive_is_validated_and_non_bundle_install_is_reveal_only() {
        let dir = TempDir::new(&std::env::temp_dir()).unwrap();
        let app = dir.path().join("Clipmini.app");
        signed_fixture(&app);
        let version = Version::parse("999.0.0").unwrap();
        assert!(valid_bundle(&app, &version));
        assert!(!valid_bundle(&app, &installed_version().unwrap()));
        let temp_dir = TempDir::new(dir.path()).unwrap();
        let zip_name = "Clipmini-arm64.zip".to_owned();
        let zip_path = temp_dir.path().join(&zip_name);
        output(
            "/usr/bin/ditto",
            &["-c", "-k", "--keepParent", app.to_str().unwrap()],
            &zip_path,
        )
        .unwrap();
        assert!(
            safe_archive(&zip_path),
            "{:?}",
            output("/usr/bin/zipinfo", &["-l"], &zip_path)
        );
        let hash = output("/usr/bin/shasum", &["-a", "256"], &zip_path).unwrap();
        let download = DownloadedRelease {
            temp_dir,
            zip_path,
            checksums: Some(format!("{}  {zip_name}", &hash[..64])),
            zip_name,
            version,
        };
        let result = prepare(download, &AtomicBool::new(false), Strings::new(false)).unwrap();
        assert!(
            matches!(result, PreparedInstall::RevealOnly { zip_path, .. } if zip_path.is_file())
        );
    }

    #[cfg(target_arch = "aarch64")]
    #[test]
    fn helper_replaces_or_rolls_back_on_signature_failure_with_literal_paths() {
        use std::os::unix::fs::MetadataExt;
        let dir = TempDir::new(&std::env::temp_dir()).unwrap();
        let target = dir.path().join("old $1 ' ;.app");
        let app = dir.path().join("Clipmini.app");
        signed_fixture(&target);
        signed_fixture(&app);
        for corrupt in [true, false] {
            let original = target.metadata().unwrap().ino();
            let install =
                prepare_replacement(&app, &target, &AtomicBool::new(false), Strings::new(false))
                    .unwrap();
            assert_eq!(install.mode, InstallMode::AdHocReplace);
            let root = install.staging.path().to_owned();
            let staged = install.staged.metadata().unwrap().ino();
            if corrupt {
                fs::write(install.staged.join("Contents/MacOS/clipmini"), b"changed").unwrap();
            }
            let script = REPLACE.replace("/usr/bin/open", "/usr/bin/true");
            let result = Command::new("/bin/sh")
                .args(["-c", &script, "test", "2147483647"])
                .arg(&target)
                .arg(root.join("previous.app"))
                .arg(&install.staged)
                .arg(&root)
                .env("CLIPMINI_ORIGINAL_HASH", &install.original_hash)
                .env("CLIPMINI_UPDATE_HASH", &install.cdhash)
                .output()
                .unwrap();
            install.staging.keep();
            assert_eq!(result.status.success(), !corrupt, "{result:?}");
            assert_eq!(
                target.metadata().unwrap().ino(),
                if corrupt { original } else { staged }
            );
            assert!(!root.exists());
        }
    }
}
