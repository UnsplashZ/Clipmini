use std::fs::{self, File};
use std::io::{self, Write};
use std::os::unix::fs::DirBuilderExt;
use std::path::{Path, PathBuf};
use std::ptr;
use std::sync::{Arc, Mutex};

use block2::{DynBlock, RcBlock};
use objc2::rc::Retained;
use objc2::runtime::AnyObject;
use objc2::{define_class, msg_send, AnyThread, ClassType, DefinedClass, Message};
use objc2_foundation::{
    ns_string, NSArray, NSBundle, NSData, NSDictionary, NSError, NSHTTPURLResponse,
    NSJSONReadingOptions, NSJSONSerialization, NSMutableURLRequest, NSNumber, NSObject,
    NSObjectProtocol, NSString, NSURLAuthenticationChallenge, NSURLAuthenticationMethodServerTrust,
    NSURLCredential, NSURLErrorDomain, NSURLErrorNotConnectedToInternet, NSURLRequest,
    NSURLResponse, NSURLSession, NSURLSessionAuthChallengeDisposition, NSURLSessionConfiguration,
    NSURLSessionDataDelegate, NSURLSessionDataTask, NSURLSessionDelegate,
    NSURLSessionResponseDisposition, NSURLSessionTask, NSURLSessionTaskDelegate, NSURL, NSUUID,
};

const RELEASES_API: &str = "https://api.github.com/repos/UnsplashZ/Clipmini/releases";
const DOWNLOAD_PREFIX: &str = "https://github.com/UnsplashZ/Clipmini/releases/download/";
const MAX_ZIP_BYTES: u64 = 128 * 1024 * 1024;
const MAX_CHECKSUM_BYTES: u64 = 1024 * 1024;
const MAX_PAGES: u8 = 2;
const MAX_PAGE_BYTES: usize = 8 * 1024 * 1024;

#[derive(Clone, Debug, Eq, Ord, PartialEq, PartialOrd)]
enum Identifier {
    Numeric(usize, String),
    Text(String),
}

#[derive(Clone, Debug, Eq, Ord, PartialEq, PartialOrd)]
enum Stage {
    Preview(Vec<Identifier>),
    Stable,
}

#[derive(Clone, Debug, Eq, Ord, PartialEq, PartialOrd)]
pub(crate) struct Version {
    core: [u64; 3],
    stage: Stage,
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

impl Version {
    pub(crate) fn parse(tag: &str) -> Option<Self> {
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

pub(crate) fn installed_version() -> Option<Version> {
    super::bundle_string(
        &NSBundle::mainBundle(),
        ns_string!("CFBundleShortVersionString"),
    )
    .and_then(|value| Version::parse(&value.to_string()))
    .or_else(|| Version::parse(env!("CARGO_PKG_VERSION")))
}

#[derive(Clone, Debug)]
pub(crate) struct Release {
    pub(crate) tag: String,
    pub(crate) version: Version,
    pub(crate) download_url: Option<String>,
    pub(crate) download_name: Option<String>,
    pub(crate) download_size: Option<u64>,
    pub(crate) checksums_url: Option<String>,
    invalid_checksums: bool,
}

#[derive(Clone, Debug, Default)]
pub(crate) struct Releases {
    pub(crate) stable: Option<Release>,
}

impl Release {
    pub(crate) fn html_url(&self) -> String {
        // Version::parse admits only ASCII version tags with no path components.
        format!(
            "https://github.com/UnsplashZ/Clipmini/releases/tag/{}",
            self.tag
        )
    }

    fn from_entry(tag: String, version: Version, entry: &NSDictionary) -> Self {
        let mut release = Self {
            tag,
            version,
            download_url: None,
            download_name: None,
            download_size: None,
            checksums_url: None,
            invalid_checksums: false,
        };
        let Some(assets) = entry
            .objectForKey(ns_string!("assets"))
            .and_then(|value| value.downcast::<NSArray<AnyObject>>().ok())
        else {
            return release;
        };
        let mut best = 0;
        for asset in &assets {
            let Some(asset) = asset.downcast_ref::<NSDictionary>() else {
                continue;
            };
            let string = |key: &NSString| {
                asset
                    .objectForKey(key)
                    .and_then(|value| value.downcast::<NSString>().ok())
                    .map(|value| value.to_string())
            };
            let Some(name) = string(ns_string!("name")) else {
                continue;
            };
            let url = string(ns_string!("browser_download_url"))
                .filter(|url| *url == format!("{DOWNLOAD_PREFIX}{}/{name}", release.tag));
            if name == "SHA256SUMS.txt" {
                // A broken manifest link must never downgrade a checked download.
                release.invalid_checksums |= url.is_none() || release.checksums_url.is_some();
                release.checksums_url = url;
                continue;
            }
            let Some(url) = url else { continue };
            let rank = archive_rank(&name);
            if rank > best {
                best = rank;
                release.download_name = Some(name);
                release.download_url = Some(url);
                release.download_size = asset
                    .objectForKey(ns_string!("size"))
                    .and_then(|value| value.downcast::<NSNumber>().ok())
                    .and_then(|number| number.to_string().parse().ok());
            }
        }
        release
    }
}

fn archive_rank(name: &str) -> u8 {
    if !name.ends_with(".zip") || name.contains(['/', '\\']) || name.chars().any(char::is_control) {
        return 0;
    }
    let lower = name.to_ascii_lowercase();
    if lower.contains("windows") {
        return 0;
    }
    if ["x86_64", "amd64", "intel", "x64"]
        .iter()
        .any(|arch| lower.contains(arch))
        && !lower.contains("arm64")
    {
        return 0;
    }
    if name.starts_with("Clipmini-") && name.ends_with("-arm64.zip") {
        4
    } else if lower.contains("arm64") {
        3
    } else if name.starts_with("Clipmini-") {
        2
    } else {
        1
    }
}

impl Releases {
    pub(crate) fn stable_update(&self, installed: Option<&Version>) -> Option<&Release> {
        let installed = installed?;
        self.stable
            .as_ref()
            .filter(|release| release.download_url.is_some() && release.version > *installed)
    }

    pub(crate) fn update(&self, installed: Option<&Version>) -> Option<&Release> {
        self.stable_update(installed)
    }

    fn needs_page(&self, page: u8, next: bool, _installed: Option<&Version>) -> bool {
        next && page < MAX_PAGES && self.stable.is_none()
    }

    fn add_page(&mut self, data: &NSData) -> Result<(), ()> {
        if data.length() > MAX_PAGE_BYTES {
            return Err(());
        }
        let releases = NSJSONSerialization::JSONObjectWithData_options_error(
            data,
            NSJSONReadingOptions::empty(),
        )
        .map_err(|_| ())?
        .downcast::<NSArray<AnyObject>>()
        .map_err(|_| ())?;

        for entry in &releases {
            let entry = entry.downcast::<NSDictionary>().map_err(|_| ())?;
            let boolean = |key: &NSString| {
                let number = entry
                    .objectForKey(key)
                    .and_then(|value| value.downcast::<NSNumber>().ok())
                    .ok_or(())?;
                let value = number.boolValue();
                ptr::eq(&*number, &*NSNumber::numberWithBool(value))
                    .then_some(value)
                    .ok_or(())
            };
            if boolean(ns_string!("draft"))? || boolean(ns_string!("prerelease"))? {
                continue;
            }
            let tag = entry
                .objectForKey(ns_string!("tag_name"))
                .and_then(|tag| tag.downcast::<NSString>().ok())
                .ok_or(())?
                .to_string();
            let Some(version) = Version::parse(&tag) else {
                continue;
            };
            if version.stage != Stage::Stable {
                continue;
            }
            if self
                .stable
                .as_ref()
                .is_none_or(|current| version > current.version)
            {
                let release = Release::from_entry(tag, version, &entry);
                if release.download_url.is_some() {
                    self.stable = Some(release);
                }
            }
        }
        Ok(())
    }
}

define_class!(
    #[unsafe(super = NSObject)]
    struct ReleaseSessionDelegate;

    unsafe impl NSObjectProtocol for ReleaseSessionDelegate {}
    unsafe impl NSURLSessionDelegate for ReleaseSessionDelegate {
        #[unsafe(method(URLSession:didReceiveChallenge:completionHandler:))]
        unsafe fn session_challenge(
            &self,
            _session: &NSURLSession,
            challenge: &NSURLAuthenticationChallenge,
            completion: &DynBlock<
                dyn Fn(NSURLSessionAuthChallengeDisposition, *mut NSURLCredential),
            >,
        ) {
            answer_challenge(challenge, completion);
        }
    }

    unsafe impl NSURLSessionTaskDelegate for ReleaseSessionDelegate {
        #[unsafe(method(URLSession:task:willPerformHTTPRedirection:newRequest:completionHandler:))]
        unsafe fn decline_redirect(
            &self,
            _session: &NSURLSession,
            _task: &NSURLSessionTask,
            _response: &NSHTTPURLResponse,
            _request: &NSURLRequest,
            completion: &DynBlock<dyn Fn(*mut NSURLRequest)>,
        ) {
            completion.call((ptr::null_mut(),));
        }

        #[unsafe(method(URLSession:task:didReceiveChallenge:completionHandler:))]
        unsafe fn task_challenge(
            &self,
            _session: &NSURLSession,
            _task: &NSURLSessionTask,
            challenge: &NSURLAuthenticationChallenge,
            completion: &DynBlock<
                dyn Fn(NSURLSessionAuthChallengeDisposition, *mut NSURLCredential),
            >,
        ) {
            answer_challenge(challenge, completion);
        }
    }
);

fn answer_challenge(
    challenge: &NSURLAuthenticationChallenge,
    completion: &DynBlock<dyn Fn(NSURLSessionAuthChallengeDisposition, *mut NSURLCredential)>,
) {
    let method = challenge.protectionSpace().authenticationMethod();
    let disposition = if &*method == unsafe { NSURLAuthenticationMethodServerTrust } {
        NSURLSessionAuthChallengeDisposition::PerformDefaultHandling
    } else {
        NSURLSessionAuthChallengeDisposition::CancelAuthenticationChallenge
    };
    completion.call((disposition, ptr::null_mut()));
}

#[derive(Debug, PartialEq, Eq)]
pub(crate) enum CheckError {
    Offline,
    RateLimited(Option<i64>),
    Failed,
}

type Completion = dyn Fn(Result<Releases, CheckError>) + Send + Sync;

fn session_config() -> Retained<NSURLSessionConfiguration> {
    let config = NSURLSessionConfiguration::ephemeralSessionConfiguration();
    config.setHTTPShouldSetCookies(false);
    config.setHTTPCookieStorage(None);
    config.setURLCredentialStorage(None);
    config.setURLCache(None);
    config
}

const CACHE_ETAG_KEY: &str = "ClipminiUpdateETag";
const CACHE_TAG_KEY: &str = "ClipminiUpdateCachedTag";
const CACHE_NAME_KEY: &str = "ClipminiUpdateCachedName";
const CACHE_URL_KEY: &str = "ClipminiUpdateCachedURL";
const CACHE_SIZE_KEY: &str = "ClipminiUpdateCachedSize";
const CACHE_CHECKSUMS_KEY: &str = "ClipminiUpdateCachedChecksums";
const CACHE_INVALID_CHECKSUMS_KEY: &str = "ClipminiUpdateCachedInvalidChecksums";

fn defaults_string(defaults: &objc2_foundation::NSUserDefaults, key: &str) -> Option<String> {
    defaults
        .stringForKey(&NSString::from_str(key))
        .map(|s| s.to_string())
}

fn load_cached_check() -> Option<(String, Releases)> {
    let defaults = objc2_foundation::NSUserDefaults::standardUserDefaults();
    let etag = defaults_string(&defaults, CACHE_ETAG_KEY)?;
    if etag.is_empty() {
        return None;
    }
    let tag = defaults_string(&defaults, CACHE_TAG_KEY)?;
    if tag.is_empty() {
        return Some((etag, Releases::default()));
    }
    let version = Version::parse(&tag)?;
    let download_url = defaults_string(&defaults, CACHE_URL_KEY);
    let download_name = defaults_string(&defaults, CACHE_NAME_KEY);
    let download_size =
        defaults_string(&defaults, CACHE_SIZE_KEY).and_then(|s| s.parse::<u64>().ok());
    let checksums_url = defaults_string(&defaults, CACHE_CHECKSUMS_KEY);
    let invalid_checksums =
        defaults.boolForKey(&NSString::from_str(CACHE_INVALID_CHECKSUMS_KEY));
    Some((
        etag,
        Releases {
            stable: Some(Release {
                tag,
                version,
                download_url,
                download_name,
                download_size,
                checksums_url,
                invalid_checksums,
            }),
        },
    ))
}

fn save_cached_check(etag: &str, releases: &Releases) {
    let defaults = objc2_foundation::NSUserDefaults::standardUserDefaults();
    let set = |key: &str, value: Option<&str>| {
        let key = NSString::from_str(key);
        match value {
            Some(value) => unsafe {
                defaults.setObject_forKey(Some(&*NSString::from_str(value)), &key)
            },
            None => defaults.removeObjectForKey(&key),
        }
    };
    set(CACHE_ETAG_KEY, Some(etag));
    if let Some(release) = releases.stable.as_ref() {
        let size = release.download_size.map(|n| n.to_string());
        set(CACHE_TAG_KEY, Some(&release.tag));
        set(CACHE_NAME_KEY, release.download_name.as_deref());
        set(CACHE_URL_KEY, release.download_url.as_deref());
        set(CACHE_SIZE_KEY, size.as_deref());
        set(CACHE_CHECKSUMS_KEY, release.checksums_url.as_deref());
        defaults.setBool_forKey(
            release.invalid_checksums,
            &NSString::from_str(CACHE_INVALID_CHECKSUMS_KEY),
        );
    } else {
        set(CACHE_TAG_KEY, Some(""));
        set(CACHE_NAME_KEY, None);
        set(CACHE_URL_KEY, None);
        set(CACHE_SIZE_KEY, None);
        set(CACHE_CHECKSUMS_KEY, None);
        defaults.removeObjectForKey(&NSString::from_str(CACHE_INVALID_CHECKSUMS_KEY));
    }
}

fn clear_cached_check() {
    let defaults = objc2_foundation::NSUserDefaults::standardUserDefaults();
    for key in [
        CACHE_ETAG_KEY,
        CACHE_TAG_KEY,
        CACHE_NAME_KEY,
        CACHE_URL_KEY,
        CACHE_SIZE_KEY,
        CACHE_CHECKSUMS_KEY,
        CACHE_INVALID_CHECKSUMS_KEY,
    ] {
        defaults.removeObjectForKey(&NSString::from_str(key));
    }
}

pub(crate) fn check(
    installed: Option<Version>,
    complete: impl Fn(Result<Releases, CheckError>) + Send + Sync + 'static,
) {
    let config = session_config();
    config.setTimeoutIntervalForRequest(10.0);
    config.setTimeoutIntervalForResource(15.0);
    let delegate: Retained<ReleaseSessionDelegate> =
        unsafe { msg_send![ReleaseSessionDelegate::class(), new] };
    let session = unsafe {
        NSURLSession::sessionWithConfiguration_delegate_delegateQueue(
            &config,
            Some(objc2::runtime::ProtocolObject::from_ref(&*delegate)),
            None,
        )
    };
    let cached = load_cached_check();
    fetch_page(
        &session,
        1,
        Releases::default(),
        installed,
        cached,
        None,
        Arc::new(complete),
    );
}

fn releases_url(page: u8) -> String {
    format!("{RELEASES_API}?per_page=100&page={page}")
}

#[cfg(test)]
fn page_request(page: u8) -> Retained<NSMutableURLRequest> {
    page_request_with_etag(page, None)
}

fn page_request_with_etag(page: u8, etag: Option<&str>) -> Retained<NSMutableURLRequest> {
    let url = NSURL::URLWithString(&NSString::from_str(&releases_url(page)))
        .expect("valid Clipmini releases URL");
    let request = NSMutableURLRequest::requestWithURL(&url);
    request.setValue_forHTTPHeaderField(
        Some(ns_string!("application/vnd.github+json")),
        ns_string!("Accept"),
    );
    request.setValue_forHTTPHeaderField(Some(ns_string!("Clipmini")), ns_string!("User-Agent"));
    if let Some(etag) = etag {
        request.setValue_forHTTPHeaderField(
            Some(&NSString::from_str(etag)),
            ns_string!("If-None-Match"),
        );
    }
    request.setHTTPShouldHandleCookies(false);
    request
}

fn retry_after_ms(response: &NSHTTPURLResponse, now_ms: i64) -> Option<i64> {
    if let Some(seconds) = response
        .valueForHTTPHeaderField(ns_string!("Retry-After"))
        .and_then(|value| value.to_string().trim().parse::<i64>().ok())
        .filter(|&seconds| seconds > 0)
    {
        return Some(seconds.saturating_mul(1_000));
    }
    let reset_secs = response
        .valueForHTTPHeaderField(ns_string!("X-RateLimit-Reset"))
        .and_then(|value| value.to_string().trim().parse::<i64>().ok())?;
    let wait = reset_secs.saturating_mul(1_000).saturating_sub(now_ms);
    (wait > 0).then_some(wait)
}

fn check_response(response: &NSHTTPURLResponse) -> Result<(), CheckError> {
    match response.statusCode() {
        200 => Ok(()),
        429 => Err(CheckError::RateLimited(retry_after_ms(
            response,
            clipmini::now_millis(),
        ))),
        403 if response
            .valueForHTTPHeaderField(ns_string!("X-RateLimit-Remaining"))
            .as_deref()
            == Some(ns_string!("0"))
            || response
                .valueForHTTPHeaderField(ns_string!("Retry-After"))
                .is_some() =>
        {
            Err(CheckError::RateLimited(retry_after_ms(
                response,
                clipmini::now_millis(),
            )))
        }
        _ => Err(CheckError::Failed),
    }
}

fn fetch_page(
    session: &NSURLSession,
    page: u8,
    releases: Releases,
    installed: Option<Version>,
    cached: Option<(String, Releases)>,
    page1_etag: Option<String>,
    complete: Arc<Completion>,
) {
    let active_session = session.retain();
    let request_etag = (page == 1)
        .then(|| cached.as_ref().map(|(etag, _)| etag.as_str()))
        .flatten();
    let request = page_request_with_etag(page, request_etag);
    let handler = RcBlock::new(
        move |data: *mut NSData, response: *mut NSURLResponse, error: *mut NSError| {
            let mut releases = releases.clone();
            let mut next_etag = page1_etag.clone();
            let mut from_cache = false;
            let result = (|| {
                if let Some(error) = unsafe { error.as_ref() } {
                    if &*error.domain() == unsafe { NSURLErrorDomain }
                        && error.code() == NSURLErrorNotConnectedToInternet
                    {
                        return Err(CheckError::Offline);
                    }
                    return Err(CheckError::Failed);
                }
                let response = unsafe { response.as_ref() }
                    .and_then(|value| value.downcast_ref::<NSHTTPURLResponse>())
                    .ok_or(CheckError::Failed)?;
                if page == 1 && response.statusCode() == 304 {
                    if let Some((_, cached_releases)) = cached.as_ref() {
                        releases = cached_releases.clone();
                        from_cache = true;
                        return Ok(false);
                    }
                }
                check_response(response)?;
                if page == 1 {
                    next_etag = response
                        .valueForHTTPHeaderField(ns_string!("ETag"))
                        .map(|value| value.to_string())
                        .filter(|value| !value.is_empty());
                }
                let data = unsafe { data.as_ref() }.ok_or(CheckError::Failed)?;
                releases.add_page(data).map_err(|_| CheckError::Failed)?;
                let next = response
                    .valueForHTTPHeaderField(ns_string!("Link"))
                    .is_some_and(|link| {
                        link.to_string()
                            .split(',')
                            .any(|part| part.contains("rel=\"next\""))
                    });
                Ok(releases.needs_page(page, next, installed.as_ref()))
            })();
            if matches!(result, Ok(true)) {
                fetch_page(
                    &active_session,
                    page + 1,
                    releases,
                    installed.clone(),
                    None,
                    next_etag,
                    Arc::clone(&complete),
                );
            } else {
                if result.is_ok() && !from_cache {
                    match next_etag.as_deref() {
                        Some(etag) => save_cached_check(etag, &releases),
                        None => clear_cached_check(),
                    }
                }
                active_session.finishTasksAndInvalidate();
                complete(result.map(|_| releases));
            }
        },
    );
    unsafe { session.dataTaskWithRequest_completionHandler(&request, &handler) }.resume();
}

fn trusted_download_url(url: &NSURL) -> bool {
    url.scheme()
        .is_some_and(|scheme| scheme.to_string().eq_ignore_ascii_case("https"))
        && url.user().is_none()
        && url.password().is_none()
        && url.port().is_none_or(|port| port.integerValue() == 443)
        && url.host().is_some_and(|host| {
            matches!(
                host.to_string().to_ascii_lowercase().as_str(),
                "github.com"
                    | "api.github.com"
                    | "objects.githubusercontent.com"
                    | "release-assets.githubusercontent.com"
                    | "github-releases.githubusercontent.com"
            )
        })
}

#[derive(Debug)]
pub(crate) enum DownloadError {
    Cancelled,
    InvalidAsset,
    TooLarge,
    Network,
    Storage,
    Checksum,
}

// Keep the directory private and tie cleanup to the last consumer, including
// results discarded by the UI after a cancellation.
#[derive(Debug)]
pub(crate) struct TempDir(PathBuf);

impl TempDir {
    pub(super) fn new(parent: &Path) -> io::Result<Self> {
        let path = parent.join(format!(".Clipmini-update-{}", NSUUID::UUID().UUIDString()));
        fs::DirBuilder::new().mode(0o700).create(&path)?;
        Ok(Self(path))
    }

    pub(crate) fn path(&self) -> &Path {
        &self.0
    }

    pub(super) fn keep(mut self) {
        self.0.clear();
    }
}

impl Drop for TempDir {
    fn drop(&mut self) {
        if !self.0.as_os_str().is_empty() {
            if let Err(error) = fs::remove_dir_all(&self.0) {
                eprintln!("Could not remove update directory: {error}");
            }
        }
    }
}

pub(crate) struct DownloadedRelease {
    pub(crate) temp_dir: TempDir,
    pub(crate) zip_path: PathBuf,
    pub(crate) zip_name: String,
    pub(super) version: Version,
    pub(crate) checksums: Option<String>,
}

pub(crate) struct DownloadHandle {
    session: Option<Retained<NSURLSession>>,
    cancelled: Arc<Mutex<bool>>,
}

impl DownloadHandle {
    pub(crate) fn cancel(&self) {
        *self.cancelled.lock().unwrap() = true;
        if let Some(session) = &self.session {
            session.invalidateAndCancel();
        }
    }
}

impl Drop for DownloadHandle {
    fn drop(&mut self) {
        self.cancel();
    }
}

type DownloadCompletion = Box<dyn FnOnce(Result<DownloadedRelease, DownloadError>) + Send>;

struct Transfer {
    download: DownloadedRelease,
    zip: File,
    manifest_url: Option<Retained<NSURL>>,
    manifest: Option<Vec<u8>>,
    received: u64,
    expected: Option<u64>,
    complete: DownloadCompletion,
}

impl Transfer {
    fn fail(self, error: DownloadError) {
        drop(self.zip);
        drop(self.download);
        (self.complete)(Err(error));
    }

    fn limit(&self) -> u64 {
        if self.manifest.is_some() {
            MAX_CHECKSUM_BYTES
        } else {
            MAX_ZIP_BYTES
        }
    }

    fn response(&mut self, response: &NSURLResponse) -> Result<(), DownloadError> {
        let response = response
            .downcast_ref::<NSHTTPURLResponse>()
            .ok_or(DownloadError::Network)?;
        if response.statusCode() != 200
            || !response.URL().is_some_and(|url| trusted_download_url(&url))
        {
            return Err(DownloadError::Network);
        }
        // NSURLSession transparently decompresses gzip/deflate/br bodies while
        // expectedContentLength reports the compressed wire size. Only compare
        // against expectedContentLength when the response is not encoded.
        let encoded = response
            .valueForHTTPHeaderField(ns_string!("Content-Encoding"))
            .is_some_and(|value| {
                let value = value.to_string();
                let value = value.trim();
                !value.is_empty() && !value.eq_ignore_ascii_case("identity")
            });
        if !encoded {
            let length = u64::try_from(response.expectedContentLength()).ok();
            if length.is_some_and(|size| size > self.limit()) {
                return Err(DownloadError::TooLarge);
            }
            self.expected = self.expected.or(length);
        }
        Ok(())
    }

    fn receive(&mut self, data: &NSData) -> Result<(), DownloadError> {
        let next = self.received + data.length() as u64;
        if next > self.limit() {
            return Err(DownloadError::TooLarge);
        }
        if self.expected.is_some_and(|size| next > size) {
            return Err(DownloadError::Network);
        }
        // NSURLSession owns the immutable bytes for the duration of this callback.
        let bytes = unsafe { data.as_bytes_unchecked() };
        if let Some(manifest) = &mut self.manifest {
            manifest.extend_from_slice(bytes);
        } else {
            self.zip
                .write_all(bytes)
                .map_err(|_| DownloadError::Storage)?;
        }
        self.received = next;
        Ok(())
    }

    fn finish(&mut self) -> Result<(), DownloadError> {
        if self.received == 0 || self.expected.is_some_and(|size| size != self.received) {
            return Err(DownloadError::Network);
        }
        if let Some(bytes) = self.manifest.take() {
            self.download.checksums =
                Some(String::from_utf8(bytes).map_err(|_| DownloadError::Checksum)?);
        }
        Ok(())
    }
}

struct DownloadIvars {
    transfer: Mutex<Option<Transfer>>,
    progress: Box<dyn Fn(u64, u64) + Send + Sync>,
    cancelled: Arc<Mutex<bool>>,
}

define_class!(
    #[unsafe(super = NSObject)]
    #[ivars = DownloadIvars]
    struct DownloadDelegate;

    unsafe impl NSObjectProtocol for DownloadDelegate {}
    unsafe impl NSURLSessionDelegate for DownloadDelegate {
        #[unsafe(method(URLSession:didReceiveChallenge:completionHandler:))]
        unsafe fn session_challenge(
            &self,
            _session: &NSURLSession,
            challenge: &NSURLAuthenticationChallenge,
            completion: &DynBlock<
                dyn Fn(NSURLSessionAuthChallengeDisposition, *mut NSURLCredential),
            >,
        ) {
            answer_challenge(challenge, completion);
        }

        #[unsafe(method(URLSession:didBecomeInvalidWithError:))]
        fn invalidated(&self, _session: &NSURLSession, _error: Option<&NSError>) {
            let pending = self.ivars().transfer.lock().unwrap().take();
            if let Some(transfer) = pending {
                transfer.fail(self.failure());
            }
        }
    }

    unsafe impl NSURLSessionTaskDelegate for DownloadDelegate {
        #[unsafe(method(URLSession:task:willPerformHTTPRedirection:newRequest:completionHandler:))]
        unsafe fn redirect(
            &self,
            _session: &NSURLSession,
            _task: &NSURLSessionTask,
            _response: &NSHTTPURLResponse,
            request: &NSURLRequest,
            completion: &DynBlock<dyn Fn(*mut NSURLRequest)>,
        ) {
            // A cross-host redirect can discard the original request headers.
            let redirected = request
                .URL()
                .filter(|url| trusted_download_url(url))
                .map(|url| download_request(&url));
            completion.call((redirected.as_deref().map_or(ptr::null_mut(), |request| {
                ptr::from_ref::<NSURLRequest>(request).cast_mut()
            }),));
        }

        #[unsafe(method(URLSession:task:didReceiveChallenge:completionHandler:))]
        unsafe fn task_challenge(
            &self,
            _session: &NSURLSession,
            _task: &NSURLSessionTask,
            challenge: &NSURLAuthenticationChallenge,
            completion: &DynBlock<
                dyn Fn(NSURLSessionAuthChallengeDisposition, *mut NSURLCredential),
            >,
        ) {
            answer_challenge(challenge, completion);
        }

        #[unsafe(method(URLSession:task:didCompleteWithError:))]
        fn finished(
            &self,
            session: &NSURLSession,
            _task: &NSURLSessionTask,
            error: Option<&NSError>,
        ) {
            let Some(mut transfer) = self.ivars().transfer.lock().unwrap().take() else {
                return;
            };
            // Do not create a manifest task after cancel() invalidates this session.
            let cancelled = self.ivars().cancelled.lock().unwrap();
            let result = if *cancelled {
                Err(DownloadError::Cancelled)
            } else if error.is_some() {
                Err(DownloadError::Network)
            } else {
                transfer.finish()
            };
            if result.is_ok() {
                if let Some(url) = transfer.manifest_url.take() {
                    transfer.manifest = Some(Vec::new());
                    transfer.received = 0;
                    transfer.expected = None;
                    *self.ivars().transfer.lock().unwrap() = Some(transfer);
                    let request = download_request(&url);
                    session.dataTaskWithRequest(&request).resume();
                    return;
                }
            }
            drop(cancelled);
            session.finishTasksAndInvalidate();
            match result {
                Ok(()) => (transfer.complete)(Ok(transfer.download)),
                Err(error) => transfer.fail(error),
            }
        }
    }

    unsafe impl NSURLSessionDataDelegate for DownloadDelegate {
        #[unsafe(method(URLSession:dataTask:didReceiveResponse:completionHandler:))]
        unsafe fn response(
            &self,
            session: &NSURLSession,
            _task: &NSURLSessionDataTask,
            response: &NSURLResponse,
            completion: &DynBlock<dyn Fn(NSURLSessionResponseDisposition)>,
        ) {
            let Some(mut transfer) = self.ivars().transfer.lock().unwrap().take() else {
                completion.call((NSURLSessionResponseDisposition::Cancel,));
                return;
            };
            if let Err(error) = transfer.response(response) {
                completion.call((NSURLSessionResponseDisposition::Cancel,));
                session.finishTasksAndInvalidate();
                transfer.fail(error);
            } else {
                *self.ivars().transfer.lock().unwrap() = Some(transfer);
                completion.call((NSURLSessionResponseDisposition::Allow,));
            }
        }

        #[unsafe(method(URLSession:dataTask:didReceiveData:))]
        fn received(&self, session: &NSURLSession, _task: &NSURLSessionDataTask, data: &NSData) {
            let mut current = self.ivars().transfer.lock().unwrap();
            let Some(transfer) = current.as_mut() else {
                return;
            };
            if let Err(error) = transfer.receive(data) {
                let failed = current.take().unwrap();
                drop(current);
                session.invalidateAndCancel();
                failed.fail(error);
            } else if transfer.manifest.is_none() {
                let progress = (transfer.received, transfer.expected.unwrap_or(0));
                drop(current);
                (self.ivars().progress)(progress.0, progress.1);
            }
        }
    }
);

impl DownloadDelegate {
    fn failure(&self) -> DownloadError {
        if *self.ivars().cancelled.lock().unwrap() {
            DownloadError::Cancelled
        } else {
            DownloadError::Network
        }
    }
}

fn asset_url(value: &str) -> Result<Retained<NSURL>, DownloadError> {
    NSURL::URLWithString(&NSString::from_str(value))
        .filter(|url| value.starts_with(DOWNLOAD_PREFIX) && trusted_download_url(url))
        .ok_or(DownloadError::InvalidAsset)
}

/// Progress reports zero expected bytes when neither GitHub nor HTTP supplies a size.
pub(crate) fn download_release(
    release: &Release,
    progress: impl Fn(u64, u64) + Send + Sync + 'static,
    complete: impl FnOnce(Result<DownloadedRelease, DownloadError>) + Send + 'static,
) -> DownloadHandle {
    let setup = (|| {
        let name = release
            .download_name
            .as_ref()
            .filter(|name| archive_rank(name) > 0)
            .ok_or(DownloadError::InvalidAsset)?;
        let url = asset_url(
            release
                .download_url
                .as_deref()
                .ok_or(DownloadError::InvalidAsset)?,
        )?;
        if release.invalid_checksums {
            return Err(DownloadError::Checksum);
        }
        let manifest_url = asset_url(
            release
                .checksums_url
                .as_deref()
                .ok_or(DownloadError::Checksum)?,
        )?;
        if release
            .download_size
            .is_some_and(|size| size > MAX_ZIP_BYTES)
        {
            return Err(DownloadError::TooLarge);
        }
        let temp_dir = TempDir::new(&std::env::temp_dir()).map_err(|_| DownloadError::Storage)?;
        let zip_path = temp_dir.path().join(name);
        let zip = File::create_new(&zip_path).map_err(|_| DownloadError::Storage)?;
        let download = DownloadedRelease {
            temp_dir,
            zip_path,
            zip_name: name.clone(),
            version: release.version.clone(),
            checksums: None,
        };
        Ok((url, manifest_url, download, zip))
    })();
    let (url, manifest_url, download, zip) = match setup {
        Ok(values) => values,
        Err(error) => {
            complete(Err(error));
            return DownloadHandle {
                session: None,
                cancelled: Arc::default(),
            };
        }
    };
    let transfer = Transfer {
        download,
        zip,
        manifest_url: Some(manifest_url),
        manifest: None,
        received: 0,
        expected: release.download_size,
        complete: Box::new(complete),
    };
    let cancelled = Arc::new(Mutex::new(false));
    let session = download_session(transfer, progress, Arc::clone(&cancelled));
    let request = download_request(&url);
    session.dataTaskWithRequest(&request).resume();
    DownloadHandle {
        session: Some(session),
        cancelled,
    }
}

fn download_request(url: &NSURL) -> Retained<NSMutableURLRequest> {
    let request = NSMutableURLRequest::requestWithURL(url);
    request.setHTTPShouldHandleCookies(false);
    request
        .setValue_forHTTPHeaderField(Some(ns_string!("identity")), ns_string!("Accept-Encoding"));
    request
}

fn download_session(
    transfer: Transfer,
    progress: impl Fn(u64, u64) + Send + Sync + 'static,
    cancelled: Arc<Mutex<bool>>,
) -> Retained<NSURLSession> {
    let delegate = DownloadDelegate::alloc().set_ivars(DownloadIvars {
        transfer: Mutex::new(Some(transfer)),
        progress: Box::new(progress),
        cancelled,
    });
    let delegate: Retained<DownloadDelegate> = unsafe { msg_send![super(delegate), init] };
    let config = session_config();
    config.setTimeoutIntervalForRequest(30.0);
    config.setTimeoutIntervalForResource(600.0);
    unsafe {
        NSURLSession::sessionWithConfiguration_delegate_delegateQueue(
            &config,
            Some(objc2::runtime::ProtocolObject::from_ref(&*delegate)),
            None,
        )
    }
}

#[cfg(test)]
mod tests {
    use super::*;

    fn test_transfer() -> (Transfer, std::sync::mpsc::Receiver<Option<DownloadError>>) {
        let temp_dir = TempDir::new(&std::env::temp_dir()).unwrap();
        let root = temp_dir.path().to_owned();
        let zip_path = root.join("test.zip");
        let zip = File::create_new(&zip_path).unwrap();
        let download = DownloadedRelease {
            temp_dir,
            zip_path,
            zip_name: "test.zip".into(),
            version: Version::parse("1.0.0").unwrap(),
            checksums: None,
        };
        let (sender, receiver) = std::sync::mpsc::channel();
        let transfer = Transfer {
            download,
            zip,
            manifest_url: None,
            manifest: None,
            received: 0,
            expected: Some(4),
            complete: Box::new(move |result| sender.send(result.err()).unwrap()),
        };
        (transfer, receiver)
    }

    #[test]
    fn identity_downloads_check_wire_length_and_encoded_downloads_check_decoded_size() {
        let url = asset_url(&format!("{DOWNLOAD_PREFIX}v1.0.0/test.zip")).unwrap();
        let request = download_request(&url);
        assert!(!request.HTTPShouldHandleCookies());
        assert_eq!(
            request
                .valueForHTTPHeaderField(ns_string!("Accept-Encoding"))
                .as_deref(),
            Some(ns_string!("identity"))
        );
        let response = |encoding: &NSString| {
            let headers = NSDictionary::from_slices(
                &[ns_string!("Content-Encoding"), ns_string!("Content-Length")],
                &[encoding, ns_string!("3")],
            );
            NSHTTPURLResponse::initWithURL_statusCode_HTTPVersion_headerFields(
                NSHTTPURLResponse::alloc(),
                &url,
                200,
                None,
                Some(&headers),
            )
            .unwrap()
        };
        let (mut transfer, _receiver) = test_transfer();
        transfer.response(&response(ns_string!("gzip"))).unwrap();
        assert_eq!(transfer.expected, Some(4));
        transfer.receive(&NSData::with_bytes(b"abcd")).unwrap();
        transfer.finish().unwrap();
        transfer.manifest = Some(Vec::new());
        transfer.received = 0;
        transfer.expected = None;
        transfer.response(&response(ns_string!("br"))).unwrap();
        assert_eq!(transfer.expected, None);
        transfer.receive(&NSData::with_bytes(b"decoded")).unwrap();
        transfer.finish().unwrap();
        assert_eq!(transfer.download.checksums.as_deref(), Some("decoded"));

        let (mut plain, receiver) = test_transfer();
        let root = plain.download.temp_dir.path().to_owned();
        plain.expected = None;
        plain.response(&response(ns_string!("Identity"))).unwrap();
        assert_eq!(plain.expected, Some(3));
        plain.receive(&NSData::with_bytes(b"ab")).unwrap();
        let error = plain.finish().unwrap_err();
        plain.fail(error);
        assert!(matches!(
            receiver.try_recv(),
            Ok(Some(DownloadError::Network))
        ));
        assert!(!root.exists());
    }

    #[test]
    fn streaming_limits_truncation_and_cancelled_session_cleanup() {
        let (mut transfer, receiver) = test_transfer();
        let root = transfer.download.temp_dir.path().to_owned();
        let chunk = NSData::with_bytes(b"ab");
        transfer.receive(&chunk).unwrap();
        assert!(matches!(transfer.finish(), Err(DownloadError::Network)));
        transfer.receive(&chunk).unwrap();
        transfer.finish().unwrap();
        assert_eq!(fs::read(&transfer.download.zip_path).unwrap(), b"abab");
        transfer.expected = None;
        transfer.received = MAX_ZIP_BYTES - 1;
        assert!(matches!(
            transfer.receive(&chunk),
            Err(DownloadError::TooLarge)
        ));
        transfer.manifest = Some(Vec::new());
        transfer.received = MAX_CHECKSUM_BYTES;
        assert!(matches!(
            transfer.receive(&chunk),
            Err(DownloadError::TooLarge)
        ));
        let cancelled = Arc::new(Mutex::new(false));
        let session = download_session(
            transfer,
            |_, _| panic!("unexpected progress"),
            Arc::clone(&cancelled),
        );
        let handle = DownloadHandle {
            session: Some(session),
            cancelled,
        };
        handle.cancel();
        assert!(matches!(
            receiver.recv_timeout(std::time::Duration::from_secs(5)),
            Ok(Some(DownloadError::Cancelled))
        ));
        assert!(!root.exists());
    }

    #[test]
    fn only_https_github_download_hosts_are_trusted() {
        let allowed = |text: &str| {
            NSURL::URLWithString(&NSString::from_str(text))
                .is_some_and(|url| trusted_download_url(&url))
        };
        for host in [
            "github.com",
            "api.github.com",
            "objects.githubusercontent.com",
            "release-assets.githubusercontent.com",
            "github-releases.githubusercontent.com",
        ] {
            assert!(allowed(&format!("https://{host}/asset?sig=123")));
            assert!(!allowed(&format!("http://{host}/asset")));
            assert!(!allowed(&format!("https://{host}.example.org/asset")));
        }
        for url in [
            "https://evil.example",
            "https://evil.example@github.com/test",
            "https://github.com@evil.example/",
            "https://github.com:8888/file",
            "file:///tmp/archive",
            "https://raw.githubusercontent.com/file",
        ] {
            assert!(!allowed(url), "{url}");
        }
        assert!(
            asset_url("https://github.com/another/project/releases/download/v1/a.zip").is_err()
        );
    }

    #[test]
    fn release_assets_prefer_clipmini_arm64_and_keep_manifest_on_same_release() {
        let mut releases = Releases::default();
        let json = r#"[
            {"tag_name":"v1.1.0","draft":false,"prerelease":false,"assets":[
                {"name":"fallback.zip","browser_download_url":"PREFIXv1.1.0/fallback.zip"},
                {"name":"Clipmini-1.1.0-arm64.zip","size":12345,"browser_download_url":"PREFIXv1.1.0/Clipmini-1.1.0-arm64.zip"},
                {"name":"Clipmini-1.1.0-9.zip","browser_download_url":"PREFIXv1.1.0/Clipmini-1.1.0-9.zip"},
                {"name":"SHA256SUMS.txt","browser_download_url":"PREFIXv1.1.0/SHA256SUMS.txt"}]}
        ]"#.replace("PREFIX", DOWNLOAD_PREFIX);
        releases
            .add_page(&NSData::with_bytes(json.as_bytes()))
            .unwrap();
        let stable = releases
            .stable_update(Version::parse("1.0.0").as_ref())
            .unwrap();
        assert_eq!(
            stable.download_name.as_deref(),
            Some("Clipmini-1.1.0-arm64.zip")
        );
        assert_eq!(stable.download_size, Some(12345));
        assert_eq!(
            stable.checksums_url,
            Some(format!("{DOWNLOAD_PREFIX}v1.1.0/SHA256SUMS.txt"))
        );
        let mut missing = stable.clone();
        missing.checksums_url = None;
        let (sender, receiver) = std::sync::mpsc::channel();
        let handle = download_release(
            &missing,
            |_, _| panic!("unexpected download"),
            move |result| sender.send(result.err()).unwrap(),
        );
        assert!(handle.session.is_none());
        assert!(matches!(
            receiver.try_recv(),
            Ok(Some(DownloadError::Checksum))
        ));
        assert!(releases.stable_update(None).is_none());
        let installed = Version::parse("1.1.0");
        assert!(releases.stable_update(installed.as_ref()).is_none());
        let newer = r#"[
            {"tag_name":"v1.2.0","draft":false,"prerelease":false,"assets":[
                {"name":"Clipmini-1.2.0-arm64.zip","browser_download_url":"https://example.org/evil.zip"},
                {"name":"../escape.zip","browser_download_url":"PREFIXv1.2.0/escape.zip"},
                {"name":"Clipmini-1.2.0-x86_64.zip","browser_download_url":"PREFIXv1.2.0/intel.zip"},
                {"name":"release.zip","browser_download_url":"PREFIXv1.2.0/release.zip"},
                {"name":"SHA256SUMS.txt","browser_download_url":"https://example.org/SHA256SUMS.txt"}]}
        ]"#.replace("PREFIX", DOWNLOAD_PREFIX);
        releases
            .add_page(&NSData::with_bytes(newer.as_bytes()))
            .unwrap();
        let update = releases.update(installed.as_ref()).unwrap();
        assert_eq!(update.download_name.as_deref(), Some("release.zip"));
        assert!(update.download_size.is_none() && update.checksums_url.is_none());
        assert!(update.invalid_checksums);
        let (sender, receiver) = std::sync::mpsc::channel();
        download_release(
            update,
            |_, _| panic!("unexpected download"),
            move |result| {
                sender.send(result.err()).unwrap();
            },
        );
        assert!(matches!(
            receiver.try_recv(),
            Ok(Some(DownloadError::Checksum))
        ));
    }

    #[test]
    fn versions_follow_semver_precedence() {
        let tagged = |tag| Version::parse(tag).unwrap();
        assert!(tagged("v0.10.0") > tagged("0.9.9"));
        assert!(tagged("0.5.0") > tagged("0.5.0-rc.11"));
        assert!(tagged("0.5.0-rc.11") > tagged("0.5.0-rc.2"));
        assert!(tagged("0.5.0-beta") > tagged("0.5.0-123"));
        assert!(tagged("0.5.0-beta.1") > tagged("0.5.0-beta"));
        assert_eq!(tagged("0.5.0+8"), tagged("v0.5.0+12"));
        for tag in ["0.5", "0.05.0", "0.5.0-rc.01", "0.5.0+", "0.5.0+8+9"] {
            assert!(Version::parse(tag).is_none(), "{tag}");
        }
    }

    fn release_page(entries: &[(&str, &str)]) -> Retained<NSData> {
        let entries = entries.iter().map(|(version, platform)| {
            let name = format!("Clipmini-{version}-{platform}.zip");
            format!(r#"{{
                "tag_name":"v{version}","draft":false,"prerelease":false,
                "assets":[{{"name":"{name}","browser_download_url":"{DOWNLOAD_PREFIX}v{version}/{name}"}}]
            }}"#)
        }).collect::<Vec<_>>();
        NSData::with_bytes(format!("[{}]", entries.join(",")).as_bytes())
    }

    #[test]
    fn windows_only_releases_do_not_stop_pagination_or_replace_a_mac_update() {
        let mut releases = Releases::default();
        let installed = Version::parse("0.5.8");
        let windows = release_page(&[("0.5.10", "windows-x64"), ("0.5.9", "windows-arm64")]);
        releases.add_page(&windows).unwrap();
        assert!(releases.stable.is_none());
        assert!(releases.update(installed.as_ref()).is_none());
        assert!(releases.needs_page(1, true, installed.as_ref()));

        let mac = release_page(&[("0.5.10", "windows-x64"), ("0.5.9", "arm64")]);
        releases.add_page(&mac).unwrap();
        assert!(!releases.needs_page(2, true, installed.as_ref()));
        releases.add_page(&windows).unwrap();
        let update = releases.stable_update(installed.as_ref()).unwrap();
        assert_eq!(
            update.download_name.as_deref(),
            Some("Clipmini-0.5.9-arm64.zip")
        );
        assert!(releases.update(Version::parse("0.5.9").as_ref()).is_none());
    }

    #[test]
    fn only_the_highest_public_stable_release_is_kept() {
        let mut releases = Releases::default();
        let fixture = r#"[
            {"tag_name":"v9.0.0","draft":true,"prerelease":false,"assets":[
                {"name":"mac.zip","browser_download_url":"PREFIXv9.0.0/mac.zip"}]},
            {"tag_name":"v0.11.0","draft":false,"prerelease":true,"assets":[
                {"name":"mac.zip","browser_download_url":"PREFIXv0.11.0/mac.zip"}]},
            {"tag_name":"v0.12.0-rc.1","draft":false,"prerelease":false,"assets":[
                {"name":"mac.zip","browser_download_url":"PREFIXv0.12.0-rc.1/mac.zip"}]},
            {"tag_name":"nightly","draft":false,"prerelease":false}
        ]"#.replace("PREFIX", DOWNLOAD_PREFIX);
        releases.add_page(&NSData::with_bytes(fixture.as_bytes())).unwrap();
        releases
            .add_page(&release_page(&[
                ("0.9.9", "arm64"),
                ("0.10.0", "arm64"),
                ("0.8.0", "arm64"),
            ]))
            .unwrap();
        let installed = Version::parse("0.10.0-rc.1");
        assert_eq!(releases.update(installed.as_ref()).unwrap().tag, "v0.10.0");
        assert_eq!(
            releases.stable_update(installed.as_ref()).unwrap().tag,
            "v0.10.0"
        );
        assert!(releases.update(Version::parse("0.10.0").as_ref()).is_none());
    }

    #[test]
    fn drafts_and_prereleases_are_ignored_even_without_stable_releases() {
        let mut releases = Releases::default();
        releases
            .add_page(&NSData::with_bytes(
                br#"[
                    {"tag_name":"v2.0.0","draft":true,"prerelease":false},
                    {"tag_name":"v1.3.0","draft":false,"prerelease":true},
                    {"tag_name":"v1.4.0-rc.1","draft":false,"prerelease":false},
                    {"tag_name":"v1.5.0-beta","draft":false,"prerelease":true}
                ]"#,
            ))
            .unwrap();
        assert!(releases.stable.is_none());
        let installed = Version::parse("1.0.0");
        assert!(releases.update(installed.as_ref()).is_none());
        assert!(releases.needs_page(1, true, installed.as_ref()));
    }

    #[test]
    fn empty_and_invalid_responses_are_distinct() {
        let mut releases = Releases::default();
        releases.add_page(&NSData::with_bytes(b"[]")).unwrap();
        assert!(releases.stable.is_none());
        for data in [
            b"invalid".as_slice(),
            br#"{"message":"rate limited"}"#,
            b"[{}]",
            br#"[{"tag_name":"v0.5.0","draft":0,"prerelease":false}]"#,
        ] {
            assert!(Releases::default()
                .add_page(&NSData::with_bytes(data))
                .is_err());
        }
    }

    #[test]
    fn pagination_stops_as_soon_as_a_newer_stable_release_is_found() {
        let mut releases = Releases::default();
        let installed = Version::parse("1.0.0");
        assert!(!releases.needs_page(1, false, installed.as_ref()));
        releases
            .add_page(&release_page(&[("1.0.0", "arm64")]))
            .unwrap();
        assert!(!releases.needs_page(1, true, installed.as_ref()));
        assert!(!releases.needs_page(MAX_PAGES, true, installed.as_ref()));
        assert!(releases.update(installed.as_ref()).is_none());
        releases
            .add_page(&release_page(&[("1.1.0", "arm64")]))
            .unwrap();
        assert!(!releases.needs_page(2, true, installed.as_ref()));
        assert!(!releases.needs_page(MAX_PAGES, true, None));
        assert_eq!(
            releases.update(installed.as_ref()).unwrap().html_url(),
            "https://github.com/UnsplashZ/Clipmini/releases/tag/v1.1.0"
        );
        assert!(releases.update(Version::parse("1.2.0").as_ref()).is_none());
        assert!(releases.update(None).is_none());
    }

    #[test]
    fn rate_limits_are_distinct_from_other_http_errors() {
        use objc2::AnyThread;
        let url = page_request(1).URL().unwrap();
        let check = |status, headers| {
            let response = NSHTTPURLResponse::initWithURL_statusCode_HTTPVersion_headerFields(
                NSHTTPURLResponse::alloc(),
                &url,
                status,
                None,
                headers,
            )
            .unwrap();
            check_response(&response)
        };
        let headers = NSDictionary::from_slices(
            &[
                ns_string!("X-RateLimit-Remaining"),
                ns_string!("Retry-After"),
            ],
            &[ns_string!("0"), ns_string!("3600")],
        );
        assert_eq!(check(200, None), Ok(()));
        assert_eq!(
            check(403, Some(&headers)),
            Err(CheckError::RateLimited(Some(3_600_000)))
        );
        assert_eq!(check(403, None), Err(CheckError::Failed));
        assert_eq!(check(429, None), Err(CheckError::RateLimited(None)));
    }

    #[test]
    fn request_contains_only_the_fixed_public_endpoint_and_page() {
        let request = page_request(2);
        let url = request.URL().unwrap();
        assert_eq!(
            releases_url(2),
            "https://api.github.com/repos/UnsplashZ/Clipmini/releases?per_page=100&page=2"
        );
        assert_eq!(url.scheme().unwrap().to_string(), "https");
        assert_eq!(url.host().unwrap().to_string(), "api.github.com");
        assert!(url
            .path()
            .unwrap()
            .to_string()
            .ends_with("/Clipmini/releases"));
        assert_eq!(url.query().unwrap().to_string(), "per_page=100&page=2");
        assert_eq!(request.HTTPMethod().to_string(), "GET");
        assert!(request.HTTPBody().is_none());
        assert!(!request.HTTPShouldHandleCookies());
        assert!(request
            .valueForHTTPHeaderField(ns_string!("Authorization"))
            .is_none());
    }
}
