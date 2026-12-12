use std::ptr;
use std::sync::Arc;

use block2::{DynBlock, RcBlock};
use objc2::rc::Retained;
use objc2::runtime::AnyObject;
use objc2::{define_class, msg_send, ClassType, Message};
use objc2_foundation::{
    ns_string, NSArray, NSData, NSDictionary, NSError, NSHTTPURLResponse, NSJSONReadingOptions,
    NSJSONSerialization, NSMutableURLRequest, NSNumber, NSObject, NSObjectProtocol, NSString,
    NSURLAuthenticationChallenge, NSURLAuthenticationMethodServerTrust, NSURLCredential,
    NSURLRequest, NSURLResponse, NSURLSession, NSURLSessionAuthChallengeDisposition,
    NSURLSessionConfiguration, NSURLSessionDelegate, NSURLSessionTask, NSURLSessionTaskDelegate,
    NSURL,
};

const RELEASES_API: &str = concat!(
    "https://api.github.com/repos/",
    env!("CARGO_PKG_AUTHORS"),
    "/Clipmini/releases"
);
const MAX_PAGES: u8 = 10;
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
pub(super) struct Version {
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
    pub(super) fn parse(tag: &str) -> Option<Self> {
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

#[derive(Clone, Debug)]
pub(super) struct Release {
    pub(super) tag: String,
    pub(super) version: Version,
}

#[derive(Clone, Debug, Default)]
pub(super) struct Releases {
    pub(super) stable: Option<Release>,
    pub(super) preview: Option<Release>,
}

impl Releases {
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
            if boolean(ns_string!("draft"))? {
                continue;
            }
            let preview = boolean(ns_string!("prerelease"))?;
            let tag = entry
                .objectForKey(ns_string!("tag_name"))
                .and_then(|tag| tag.downcast::<NSString>().ok())
                .ok_or(())?
                .to_string();
            let Some(version) = Version::parse(&tag) else {
                continue;
            };
            let channel = if preview || version.stage != Stage::Stable {
                &mut self.preview
            } else {
                &mut self.stable
            };
            if channel
                .as_ref()
                .is_none_or(|current| version > current.version)
            {
                *channel = Some(Release { tag, version });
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

type Completion = dyn Fn(Result<Releases, ()>) + Send + Sync;

pub(super) fn check(complete: impl Fn(Result<Releases, ()>) + Send + Sync + 'static) {
    let config = NSURLSessionConfiguration::ephemeralSessionConfiguration();
    config.setHTTPShouldSetCookies(false);
    config.setHTTPCookieStorage(None);
    config.setURLCredentialStorage(None);
    config.setURLCache(None);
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
    fetch_page(&session, 1, Releases::default(), Arc::new(complete));
}

fn releases_url(page: u8) -> String {
    format!("{RELEASES_API}?per_page=100&page={page}")
}

fn page_request(page: u8) -> Retained<NSMutableURLRequest> {
    let url = NSURL::URLWithString(&NSString::from_str(&releases_url(page)))
        .expect("valid Clipmini releases URL");
    let request = NSMutableURLRequest::requestWithURL(&url);
    request.setValue_forHTTPHeaderField(
        Some(ns_string!("application/vnd.github+json")),
        ns_string!("Accept"),
    );
    request.setValue_forHTTPHeaderField(Some(ns_string!("Clipmini")), ns_string!("User-Agent"));
    request.setHTTPShouldHandleCookies(false);
    request
}

fn fetch_page(session: &NSURLSession, page: u8, releases: Releases, complete: Arc<Completion>) {
    let active_session = session.retain();
    let handler = RcBlock::new(
        move |data: *mut NSData, response: *mut NSURLResponse, error: *mut NSError| {
            let mut releases = releases.clone();
            let result = (|| {
                if !error.is_null() {
                    return Err(());
                }
                let data = unsafe { data.as_ref() }.ok_or(())?;
                let response = unsafe { response.as_ref() }
                    .and_then(|value| value.downcast_ref::<NSHTTPURLResponse>())
                    .filter(|value| value.statusCode() == 200)
                    .ok_or(())?;
                releases.add_page(data)?;
                let next = response
                    .valueForHTTPHeaderField(ns_string!("Link"))
                    .is_some_and(|link| {
                        link.to_string()
                            .split(',')
                            .any(|part| part.contains("rel=\"next\""))
                    });
                Ok(next)
            })();
            match result {
                Ok(true) if page < MAX_PAGES => {
                    fetch_page(&active_session, page + 1, releases, Arc::clone(&complete));
                }
                Ok(false) => {
                    active_session.finishTasksAndInvalidate();
                    complete(Ok(releases));
                }
                _ => {
                    active_session.finishTasksAndInvalidate();
                    complete(Err(()));
                }
            }
        },
    );
    unsafe { session.dataTaskWithRequest_completionHandler(&page_request(page), &handler) }
        .resume();
}

#[cfg(test)]
mod tests {
    use super::*;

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

    #[test]
    fn public_release_fixture_keeps_stable_and_preview_separate() {
        let mut releases = Releases::default();
        let fixture = br#"[
            {"tag_name":"v9.0.0","draft":true,"prerelease":false},
            {"tag_name":"v0.9.9","draft":false,"prerelease":false},
            {"tag_name":"v0.10.0","draft":false,"prerelease":false},
            {"tag_name":"v0.11.0","draft":false,"prerelease":true},
            {"tag_name":"v0.12.0-rc.1","draft":false,"prerelease":false},
            {"tag_name":"nightly","draft":false,"prerelease":false}
        ]"#;
        releases.add_page(&NSData::with_bytes(fixture)).unwrap();
        releases
            .add_page(&NSData::with_bytes(
                br#"[{"tag_name":"v0.12.0-rc.11","draft":false,"prerelease":true}]"#,
            ))
            .unwrap();
        assert_eq!(releases.stable.unwrap().tag, "v0.10.0");
        assert_eq!(releases.preview.unwrap().tag, "v0.12.0-rc.11");
    }

    #[test]
    fn numeric_preview_and_empty_or_invalid_responses_are_distinct() {
        let mut releases = Releases::default();
        releases.add_page(&NSData::with_bytes(b"[]")).unwrap();
        assert!(releases.stable.is_none() && releases.preview.is_none());
        releases
            .add_page(&NSData::with_bytes(
                br#"[{"tag_name":"v0.5.0","draft":false,"prerelease":true}]"#,
            ))
            .unwrap();
        assert!(releases.stable.is_none());
        assert_eq!(releases.preview.unwrap().tag, "v0.5.0");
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
    fn request_contains_only_the_fixed_public_endpoint_and_page() {
        let request = page_request(2);
        let url = request.URL().unwrap();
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
